# Compatibility profile

This document is the human-readable companion to
[`compatibility-profile.json`](compatibility-profile.json). It records the
qualified, owner-only local compatibility boundary; it does not expand the
existing owner-only v0.1 launch into an unrestricted upstream claim.

## Pinned oracle

Parity uses one immutable upstream input: the Ubuntu amd64 `watchman`
4.9.0-7build4 package, containing Watchman 4.9.0 from upstream source revision
`8e0ba724d85de2c89f48161807e878667b9ed089`. The package SHA-256 is
`b043bdeaef144ea68fe8423d2e19fa7c3c9b40789609d8bdc3925d62af144ec2`; the
installed executable SHA-256 is
`2200f65fcfe997b91648ea44c003037fce03105368b599489f7c9c3c1d87410f`.
The package reports version `4.9.0` and no build-info string. Its recorded
build features are BSER v2, inotify, PCRE, and OpenSSL.

The same reproducibility record is kept here for review without requiring a
JSON parser:

| Record | Value |
| --- | --- |
| Upstream package SHA-256 | `b043bdeaef144ea68fe8423d2e19fa7c3c9b40789609d8bdc3925d62af144ec2` |
| Upstream executable SHA-256 | `2200f65fcfe997b91648ea44c003037fce03105368b599489f7c9c3c1d87410` |
| Upstream version | `4.9.0` |
| Upstream build info | `<no build info set>` |
| Upstream source revision | `8e0ba724d85de2c89f48161807e878667b9ed089` |
| Upstream build features | BSER v2, inotify, PCRE, OpenSSL |
| Rust source revision | `4390134e4226fea40cd1b8322fc65cf3327b41ee` |
| Rust toolchain | stable (`rustc 1.98.1`) |

The parity gate requires `WATCHMAN_CPP_BIN` to be an absolute executable path,
checks that digest against the machine-readable profile, and rejects the Rust
binary under test when it is the oracle. A distribution `watchman` found on
`PATH` is not an acceptable substitute for the pinned input.

## Supported boundary

The supported-host entries are the declared target boundary, not a claim that
every target has completed platform-specific certification. C00 freezes this
boundary and its Linux oracle; macOS FSEvents and APFS evidence is deferred to
C08, as required by the compatibility specification.

| Surface | Supported profile |
| --- | --- |
| Declared hosts | Linux x86_64; macOS x86_64 and arm64 |
| Runtime ownership | One local owner and its owner-only Unix socket |
| Protocol | JSON and the supported BSER v1/v2 negotiation paths |
| Commands | `clock`, `find`, `get-config`, `get-pid`, `get-sockname`, `list-capabilities`, `query`, `shutdown-server`, `trigger`, `trigger-del`, `trigger-list`, `version`, `watch-del`, `watch-del-all`, `watch-list`, `watch-project` |
| Root markers | `.watchmanconfig`, `.hg`, `.git`, `.svn` |
| Default socket | `$XDG_RUNTIME_DIR/watchman/watchman-<euid>.sock`, or `$TMP/watchman-<euid>/watchman-<euid>.sock` when the runtime directory is unset |
| State | Disabled unless `--statefile` is supplied; supplied state is disposable best-effort convenience state and byte-identical upstream state import is not claimed |
| Trigger settling | The local `.watchmanconfig` `settle` quiet period (upstream default 20 ms); upstream query `settle_period`/`settle_timeout` fields are not claimed |
| Rust build | Stable Rust, with the revision and toolchain recorded in the machine-readable profile and parity evidence |

The relevant defaults are root markers `.watchmanconfig`, `.hg`, `.git`, and
`.svn`; the owner socket is `$XDG_RUNTIME_DIR/watchman/watchman-<euid>.sock`
or `$TMP/watchman-<euid>/watchman-<euid>.sock` when the runtime directory is
unset; and explicit state files are disposable best-effort state. The profile
records a 16 MiB request-frame limit,
60-second query-lock and synchronization defaults, a 20-millisecond local
`settle` trigger quiet period, and a 256-entry pending
unilateral-event limit. Scenario runs use a five-second readiness bound, a
15-second response bound, and a three-second shutdown bound. Readiness polling
may retry connection attempts, but each semantic scenario executes exactly
once.

## Configuration boundary

The supported configuration sources are `WATCHMAN_CONFIG_FILE`, otherwise
`/etc/watchman.json`, and the root-local `.watchmanconfig`. They must contain
JSON objects. User `~/.watchman.json` files and adjacent `.default` fallback
files are outside this profile and are not loaded. A missing supported global
file is empty; malformed selected global files prevent startup or report a
reload failure without replacing the previous global configuration. A malformed
root-local file rejects its watch request.

Global root admission uses `illegal_fstypes`, `illegal_fstypes_advice`,
`enforce_root_files`, `root_files`, and legacy `root_restrict_files`. Root
markers default to `.watchmanconfig`, `.hg`, `.git`, and `.svn`, and enforcement
defaults to false. Root-local `ignore_dirs` defaults empty, `ignore_vcs`
defaults to `.git`, `.svn`, `.hg`, and `.jj`, and local `settle` defaults to
20 ms. Root-local configuration is fixed when a root is created; remove and
re-watch a root to reload it. `SIGHUP` reloads the selected global config on
the next daemon runtime poll, including dynamically read values such as idle
reaping.

## Capability negotiation

`list-capabilities` and `version` advertise only executable protocol paths:
the common capabilities in `protocol.advertised_capabilities` and the native
watcher for the running platform. Linux reports `watcher-inotify`; macOS
reports `watcher-fsevents`. The latter is a declared target capability, not
additional macOS parity evidence beyond the limitations recorded above.

An unknown or omitted capability requested through `version`'s `optional` list
is reported as `false`. A capability in its `required` list that is not
supported also reports `false` and makes negotiation fail with the protocol
error response. This profile deliberately omits the optional `watcher-eden`,
`watcher-kqueue`, `watcher-kqueue+fsevents`, and `watcher-win32` backends, plus
the unavailable `cmd-debug-fsevents-inject-drop` and
`cmd-debug-kqueue-and-fsevents-recrawl` platform-debug commands. These
omissions, and the other non-negotiation exclusions below, are intentional;
the profile does not attempt to reproduce an upstream capability snapshot.
The complete omitted optional capability list in
`compatibility-profile.json` also includes non-profile debug, logging,
subscription, synchronization, state, direct-watch, SCM, and saved-state
capabilities.

## Current C00 evidence

The required parity job currently runs on Ubuntu 24.04 amd64 against the
pinned Ubuntu Watchman package and executable recorded above. This is the only
host in `evidence_hosts` and is the only host for which this ticket claims
process-level parity evidence. macOS remains a declared target, but its native
FSEvents, case-sensitive/case-insensitive APFS, case-only rename, churn, and
recrawl evidence belongs to C08; no macOS parity job is claimed here because
the pinned oracle artifact is Linux-only.

## Evidence gate

Run the required parity job with:

```sh
WATCHMAN_CPP_BIN=/absolute/path/to/pinned/watchman \
  bash scripts/run-compatibility-parity.sh
```

The wrapper first validates the complete machine-readable profile, then uses
the profile's declared scenario names as the required set. It fails if the
oracle is missing, has the wrong digest, is the Rust executable under test,
any declared scenario is not reported as executed, an undeclared scenario is
reported, or a scenario emits an unapproved `PARITY_SKIP` marker. The harness
keeps the first operation and wire traces in the failure output. It does not
retry a mismatching or failed semantic run.

The required test configuration is the process harness at
`crates/watchman/tests/cpp_smoketest.rs`, invoked with
`--ignored --test-threads=1 --nocapture`, one semantic attempt, and no approved
skips. Every scenario named by `test_configuration.required_scenarios` must
complete successfully, with no extra executed scenario. The readiness,
socket-response, and shutdown bounds are five, 15, and three seconds
respectively.

The compatibility profile is evidence for the declared surface only. It does
not claim Windows release support, multi-user or remote operation, unsupported
watcher/debug backends, exact `rage` output, byte-identical state files,
upstream query `settle_period`/`settle_timeout` fields, or unbounded resource
usage.

## Separate v0.1 launch

The existing small owner-only v0.1 launch remains a separate release concern.
Its build, installation, diagnostics, and Unison checks are useful launch
evidence, but passing them alone does not certify this broader pinned upstream
profile.
