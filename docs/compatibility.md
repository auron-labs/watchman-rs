# Compatibility profile

This document is the human-readable companion to
[`compatibility-profile.json`](compatibility-profile.json). It records the
qualified, owner-only local compatibility boundary; it does not expand the
existing owner-only v0.1 launch into an unrestricted upstream claim.

## Primary parity target

Modern upstream revision `765774121ba10a0d4bd8c458a8a76ab44af2dfa5` is the
primary development target, matching the modern
[contract inventory](upstream-contract/README.md). Its source-derived version is
`20261017.093359.0`. This is a development snapshot, not a published release.
The target hosts remain Ubuntu 24.04 x86_64/inotify and native macOS 15
x86_64/arm64 with FSEvents. Windows remains build-and-test only.

The [modern oracle guide](testing/modern-oracle.md) builds that exact source into
a private directory using upstream getdeps, Release/static-library settings,
PCRE2, and Eden disabled. It records and validates the source origin/revision,
clean checkout, actual CMake settings, host, version, cache hash, and executable
hash. A local build digest identifies that build; it is not a cross-host
reproducibility claim. External saved-state providers, Eden, kqueue and C++ ABI
replacement are outside the owner-only native-watcher target.

`WATCHMAN_PARITY_TARGET=modern` is now the parity gate default. Selecting the
target does not certify modern parity or change daemon capabilities or the
Rust wire version. The current scenario list is the starting regression set;
the failure-triage task must reconcile version-specific assertions before
claiming qualification. Modern/legacy differences must remain named expectations,
not broad normalizations or automatic fallback to the other oracle.

## Legacy regression oracle

The explicit `WATCHMAN_PARITY_TARGET=legacy` regression lane retains the Ubuntu amd64 `watchman`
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

This is the existing declared legacy owner-only local boundary, not a claim
that every gate has run for this checkout or that modern parity is complete.
Legacy Linux qualification uses
the immutable Ubuntu package above. macOS qualification builds only upstream
source revision `8e0ba724d85de2c89f48161807e878667b9ed089` with the exact
command in `scripts/install-pinned-macos-watchman.sh`; it rejects any other
revision and never substitutes a Homebrew `watchman` binary. Its build receipt
records the clean checkout remote/revision, source directory, executable path,
reported version, and executable SHA-256. The parity gate recomputes those
live checkout and executable values on macOS
(`scripts/modern-watchman-oracle.py check --target legacy`). This digest identifies
one local build and is not claimed to reproduce across hosts.

| Surface | Supported profile |
| --- | --- |
| Declared hosts | Linux x86_64; macOS x86_64 and arm64 |
| Runtime ownership | One local owner and its owner-only Unix socket |
| Protocol | JSON and the supported BSER v1/v2 negotiation paths |
| Commands | `clock`, `find`, `get-config`, `get-pid`, `get-sockname`, `list-capabilities`, `query`, `shutdown-server`, `trigger`, `trigger-del`, `trigger-list`, `version`, `watch-del`, `watch-del-all`, `watch-list`, `watch-project` |
| Root markers | `.watchmanconfig`, `.hg`, `.git`, `.svn` |
| Default socket | `$XDG_RUNTIME_DIR/watchman/watchman-<euid>.sock`, or `${TMPDIR:-/tmp}/watchman-<euid>/watchman-<euid>.sock` when the runtime directory is unset |
| State | Unix default is adjacent to the selected listener: the normal `.sock` uses `$XDG_RUNTIME_DIR/watchman/watchman-<euid>.state` (or `${TMPDIR:-/tmp}/watchman-<euid>/watchman-<euid>.state` fallback); custom `/path/name` uses `/path/name.state`, including `name.sock.state` |
| Trigger settling | The local `.watchmanconfig` `settle` quiet period (upstream default 20 ms); upstream query `settle_period`/`settle_timeout` fields are not claimed |
| Rust build | Stable Rust, with the revision and toolchain recorded in the machine-readable profile and parity evidence |

## Glob matching

The `glob` generator and the `match`/`imatch` expression terms use a port of
upstream Watchman's `wildmatch.c` (facebook/watchman `765774121b`) over path
bytes, including its `WM_PERIOD` handling. It is applied as upstream applies it:

- The `glob` generator splits a pattern at `/`. Each ordinary component is
  matched without `WM_PATHNAME` against one path component, so `*`, `?` and
  bracket expressions (`[abc]`, `[!a]`, `[a-z]`, `[[:alpha:]]`) cannot cross a
  `/` there. A component that starts with `**` takes the rest of the pattern,
  which is matched with `WM_PATHNAME` against the rest of the path.
- The `match` term matches the base name without `WM_PATHNAME`, or with
  `scope: "wholename"` the whole relative name with it.
- Under `WM_PATHNAME`, `**` must be a whole component (`a/**/b`, `**/b`,
  `a/**`); `a**b` there is malformed and matches nothing. `**/` may match no
  directory. Without `WM_PATHNAME`, `**` is the same as `*`.
- Unless dotfiles are included (`glob_includedotfiles`, or the `includedotfiles`
  option of `match`), `WM_PERIOD` applies. It is not fnmatch's rule: a name
  that starts with `.` is rejected only when the pattern reaches a `*` before
  any literal byte has matched, so `?hidden` and `[.]hidden` match `.hidden`
  while `*` and `?*` do not. Under `WM_PATHNAME` a `/.` in the path needs a
  literal `.` after the pattern's `/`, except that the `*/` shortcut skips the
  check, and `**` crosses a nested dot directory when the pattern continues
  with a literal `.` (`**/.eslintrc.js`) or ends in `**`.
- A backslash escapes the next byte unless `glob_noescape` (`noescape`) is set;
  brackets treat a backslash as an escape either way. `imatch`,
  `case_sensitive: false` and `iname` fold ASCII case in the path and in
  unescaped pattern bytes outside brackets, so `[A]x` and `\Ax` never match
  under case folding, as upstream.
- A run of `/` in a pattern matches a single `/`; a run of `/` in the path is
  not collapsed.

`**` backtracking is pruned with upstream's abort codes, so patterns with
several `**` stay linear in the path length.

## Response shape

The pinned 4.9.0 response shape is preserved at the protocol boundary. A
`version` response omits `buildinfo` when the oracle has no build information;
`get-sockname` returns `version` and `sockname` without the Rust-only
`unix_domain` alias; and regular `query`/`since` responses omit the upstream
`debug` object. The client keeps optional
response fields tolerant for other Watchman servers.

The current source reports `4.9.0` in protocol `version` fields so clients with
legacy minimum-version checks, including Django, can select Watchman. This is
separate from the Rust crate version reported by `watchman --version` and
diagnostics. Capability negotiation and the qualification scope below still
determine which features are supported.

The relevant defaults are root markers `.watchmanconfig`, `.hg`, `.git`, and
`.svn`; the owner socket is `$XDG_RUNTIME_DIR/watchman/watchman-<euid>.sock`
or `${TMPDIR:-/tmp}/watchman-<euid>/watchman-<euid>.sock` when the runtime directory is
unset. Unless `--no-save-state` is supplied, the normal default socket uses the
adjacent `$XDG_RUNTIME_DIR/watchman/watchman-<euid>.state` statefile, or
`${TMPDIR:-/tmp}/watchman-<euid>/watchman-<euid>.state` with the temporary-directory
fallback. A custom listener `/path/name` uses `/path/name.state`, so a custom
`/path/name.sock` listener uses `/path/name.sock.state`. The profile records a 16 MiB request-frame limit (with at most 1,000,000 items per request array, object or template), which the daemon applies to what clients send; responses read by `watchman-client`, the CLI and `unison-fsmonitor` are not size limited. It also records
60-second query-lock and synchronization defaults, a 20-millisecond local
`settle` trigger quiet period, and a 256-entry pending
unilateral-event limit. Scenario runs use a five-second readiness bound, a
15-second response bound, and a three-second shutdown bound. Readiness polling
may retry connection attempts, but each semantic scenario executes exactly
once.

## Restart persistence and clean switching

On a clean same-version restart, the daemon restores watched roots and trigger
registrations from its statefile. This persistence is best-effort rather than
crash-durable. An unusable, corrupt, unreadable, or unsupported statefile
causes conservative recovery and is not overwritten for that daemon run. A root
that cannot be restored is skipped with a warning and dropped from the
statefile at the next save. On Unix filesystems that can represent non-UTF-8 path components,
watches rooted at such paths remain usable at runtime but are omitted from the
JSON statefile and must be registered again after a restart. Filesystems that
cannot represent those names (such as APFS on macOS) reject the path with
`EILSEQ`, so such a watch cannot be established there. The profile does not
claim upstream state import or byte-identical statefile compatibility.

To move from upstream without using its statefile, use this manual clean-switch
procedure. It is not an automated or seamless migration:

```sh
# Use two distinct executable paths; do not substitute one path for the other.
UPSTREAM_WATCHMAN=/opt/watchman-upstream/bin/watchman
RUST_WATCHMAN=/opt/watchman-rs/bin/watchman
SWITCH_DIR=/absolute/path/to/watchman-clean-switch
mkdir -p "$SWITCH_DIR"

# Capture the upstream registrations before stopping its daemon.
"$UPSTREAM_WATCHMAN" --output-encoding=json watch-list \
  >"$SWITCH_DIR/upstream-watch-list.json"
"$UPSTREAM_WATCHMAN" --output-encoding=json trigger-list /path/to/root \
  >"$SWITCH_DIR/upstream-triggers-root.json"

# Repeat trigger-list manually for every root in upstream-watch-list.json.
# Cleanly stop upstream. Do not pass, move, delete, or overwrite its statefile.
"$UPSTREAM_WATCHMAN" shutdown-server

# Give Rust a separate default runtime directory and therefore its own default
# socket and statefile. Do not pass --statefile.
RUST_RUNTIME_DIR=/absolute/path/to/watchman-clean-switch/rust-runtime
rust_watchman() { XDG_RUNTIME_DIR="$RUST_RUNTIME_DIR" "$RUST_WATCHMAN" "$@"; }
rust_watchman --foreground
```

In a second terminal, set the same values and define the same helper, then
re-run a watch command for each root and re-register each captured trigger
definition as JSON:

```sh
RUST_WATCHMAN=/opt/watchman-rs/bin/watchman
RUST_RUNTIME_DIR=/absolute/path/to/watchman-clean-switch/rust-runtime
rust_watchman() { XDG_RUNTIME_DIR="$RUST_RUNTIME_DIR" "$RUST_WATCHMAN" "$@"; }
rust_watchman watch /path/to/root
printf '%s\n' '["trigger", "/path/to/root", {"name":"example","command":["/path/to/command"],"append_files":true}]' \
  | rust_watchman --json-command
```

Replace the example trigger object with each definition captured in the
corresponding `upstream-triggers-*.json` file; preserve its JSON fields rather
than reusing an upstream statefile. Repeat both commands for every captured
root and trigger.

## Configuration boundary

The supported configuration sources are `WATCHMAN_CONFIG_FILE`, otherwise
`/etc/watchman.json`, and the root-local `.watchmanconfig`. Valid parsed
configuration is a JSON object. User `~/.watchman.json` files and adjacent
`.default` fallback files are outside this profile and are not loaded. A missing supported global
file is empty. A malformed selected global file logs an error at daemon startup
and uses an empty global configuration; a malformed reload reports failure
without replacing the previous global configuration. Malformed root-local JSON
is ignored for that root, while a non-object root-local file rejects its watch
request.

Global root admission uses `illegal_fstypes`, `illegal_fstypes_advice`,
`enforce_root_files`, `root_files`, and legacy `root_restrict_files`. Root
markers default to `.watchmanconfig`, `.hg`, `.git`, and `.svn`, and enforcement
defaults to false. Root-local `ignore_dirs` defaults empty, `ignore_vcs`
defaults to `.git`, `.svn`, `.hg`, and `.jj`, and local `settle` defaults to
20 ms. The `ignore_globs` setting is an addition that
upstream does not read; a config relying on it ignores less under upstream. Root-local configuration is fixed when a root is created; remove and
re-watch a root to reload it. `SIGHUP` reloads the selected global config on
the next daemon runtime poll, including dynamically read values such as idle
reaping.

A root appears as watched once its watcher is attached and the initial crawl
has finished. Attaching does not block requests for other roots; requests that
name the attaching root wait for it. A root that fails to attach is not
watched, and watch requests for it within the next 60 seconds report the same
failure without trying again.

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

## Current compatibility evidence

The declared qualification targets are Ubuntu 24.04 amd64, macOS 15 Intel,
and macOS 15 arm64. Full pinned-upstream parity is a manual qualification
check, not a routine CI job; see the [OS testing guides](testing.md#end-to-end-testing-by-os).
On macOS, qualification builds the pinned source oracle and runs the
fail-closed parity harness. Routine macOS CI separately includes a real
FSEvents watch, detected host case sensitivity, a case-only rename, rapid
churn, and recrawl recovery on temporary APFS and case-sensitive APFS images.
The process parity scenario provides the daemon-level recrawl comparison;
the native test proves both filesystems reach the live FSEvents ordinary-event
path. It injects the documented FSEvents dropped-stream classification into
that attached root's production watcher-outcome path; hosted CI does not claim
to reliably cause a kernel overflow. The profile and testing guides define required qualification
evidence; a successful routine CI run alone does not establish it.

## Evidence gate

Run the manual parity gate with:

```sh
WATCHMAN_PARITY_TARGET=legacy WATCHMAN_CPP_BIN=/absolute/path/to/pinned/watchman \
  bash scripts/run-compatibility-parity.sh
```

For the primary modern target, use the separate source-build/receipt procedure
in [the modern oracle guide](testing/modern-oracle.md). A 4.9 executable is not
accepted as a modern oracle. The existing downstream Metro release fixture has
its own pin and is not a substitute for the modern source target.

The wrapper first validates the complete machine-readable profile, then uses
the profile's declared scenario names as the required set. It fails if the
oracle is missing, has the wrong digest, is the Rust executable under test,
any declared scenario is not reported as executed, an undeclared scenario is
reported, or a scenario emits an unapproved `PARITY_SKIP` marker. The harness
keeps the first operation and wire traces in the failure output. It does not
retry a mismatching or failed semantic run.

The result adapter also rejects duplicate results, missing or inconsistent
libtest summaries, ignored required cases, and a failing test-command status.
After a scenario run, `${WATCHMAN_PARITY_LOG:-parity.log}.json` records each
required scenario as `ok`, `FAILED`, `ignored`, or `UNRUN`, including failed
runs. It retains the selected upstream revision, executable and log hashes,
host/toolchain, build-receipt hash when supplied, and fingerprints of tracked,
modified, and untracked source/test inputs. Keep the report beside its raw log;
it describes that run and must be regenerated after relevant inputs change.
Failures before scenario execution remain setup failures in the wrapper output.

The required test configuration is the process harness at
`crates/watchman/tests/cpp_smoketest/main.rs`, invoked with
`--ignored --test-threads=1 --nocapture`, one semantic attempt, and no approved
skips. Every scenario named by `test_configuration.required_scenarios` must
complete successfully, with no extra executed scenario. The readiness,
socket-response, and shutdown bounds are five, 15, and three seconds
respectively.

## Independent consumer evidence

The parity gate also runs three installed, pinned Watchman clients against each
isolated daemon: `pywatchman` 3.0.0, `fb-watchman` 2.0.2, and Rust
`watchman_client` 0.9.0. Their exact test inputs are recorded in
`compatibility-profile.json` and locked in
`tests/compatibility-consumers/`. Each client performs a version request,
`watch-project`, and a name-only query through the daemon's isolated socket.
Each query must return exactly the fixture's `consumer.txt` with fresh-instance
status; an empty or mistyped file list fails acceptance.
The consumer runner does not discover or launch an upstream executable, and a
missing client dependency is a failing parity result rather than a skip.

## Release and helper qualification gates

Before publishing a supported archive, the configured release gate verifies
the checksum-selected, host-native archive in a clean runtime: packaged
discovery and auto-spawn, watch, query, subscription acknowledgement and
delivery, forced packaged Unison helper use, diagnostics, shutdown, and
optional-state removal. Separately, the configured supported-host jobs run real
Unison `-repeat watch` with `UNISON_FSMONITOR_BACKEND=watchman` and `=notify`;
each forced mode must prove the backend it selected. These are required gates,
not evidence that either gate has run in a particular local checkout.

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
