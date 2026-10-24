# Upstream Watchman public contract inventory

This report maps upstream Watchman's executable, daemon protocol, configuration,
utilities, and exported client APIs. It is a reference for defining compatibility
and acceptance tests for this repository. It includes upstream features that
`watchman-rs` does not implement or advertise. Inclusion is not a claim of Rust
support.

Six Luna research agents produced the chapters and inventories. A coordinating
review checked registry coverage, source locations, cross-references, and selected
behavioral claims. All findings here are **source-inspected**. No upstream daemon,
SDK, or platform acceptance suite was executed for this report.

## Pinned sources

The source boundary is two immutable snapshots, retrieved on 18 October 2026:

- **Modern:** upstream `main` resolved to
  [`765774121ba10a0d4bd8c458a8a76ab44af2dfa5`](https://github.com/facebook/watchman/tree/765774121ba10a0d4bd8c458a8a76ab44af2dfa5).
  This describes that development revision, not an assertion about a published
  package or every historical Watchman release. The downloaded source archive's
  SHA-256 was `2f0a724960cf4482400005ad89e64586ca846ab221c3ce4a79ebcbbc184338bb`.
- **Legacy:** Watchman 4.9 baseline
  [`8e0ba724d85de2c89f48161807e878667b9ed089`](https://github.com/facebook/watchman/tree/8e0ba724d85de2c89f48161807e878667b9ed089),
  matching the upstream source revision in this repository's
  [compatibility profile](../compatibility-profile.json). The downloaded source
  archive's SHA-256 was `ec189eed8f927e5ea090de8623f60ddd401d9e2b2fe3c82a58d5a2f5b9c21a07`.

Archive digests identify the source downloads used for research. They are not
the package or executable digests required by the existing parity gate.

Chapters cite immutable GitHub source paths and line anchors. Website material
was read from those same snapshots. Where documentation and implementation
differ, the report identifies the distinction rather than combining them into
one version-independent promise.

## Report chapters

1. [Executable CLI and process lifecycle](cli.md) — every daemon/client option
   and short alias, argument parsing, stdin, stdout, stderr, exit behavior,
   TTY output, discovery, spawning, inherited listeners, and platform defaults.
   [CLI inventory](cli.inventory.json).
2. [Daemon commands](commands.md) — all registered commands, including debug,
   administrative, typed, legacy, and watcher-specific registrations. Request
   signatures, options, response members, errors, effects, and availability.
   [Command inventory](commands.inventory.json).
3. [Queries, expressions, fields, and clocks](queries.md) — query keys and nested
   objects, generators, every expression and result field, defaults and
   validation, scalar/object result shapes, incremental clocks, SCM, and saved
   states. [Query inventory](queries.inventory.json).
4. [Configuration and environment](configuration.md) — global and root-local
   loading, precedence, validation and defaults, root admission, security,
   watcher/backend tuning, process environment, and source-visible build knobs.
   [Configuration inventory](configuration.inventory.json).
5. [Protocol and long-lived sessions](protocol-and-sessions.md) — JSON and BSER
   framing, byte strings, header flags, capabilities, response routing,
   subscriptions, flushes, state ownership, triggers, and disconnect/restart
   behavior. [Protocol and session inventory](protocol-and-sessions.inventory.json).
6. [Tools and Python, Node, Rust, and C++ SDKs](tools-and-sdks.md) — utility
   options and IO, install manifests, public SDK methods/types/options/events,
   discovery, encoders, and error handling.
   [Tool and SDK inventory](tools-and-sdks.inventory.json).
7. [Java and Ruby SDKs](additional-sdks.md) — Java client, transport, callback,
   future and BSER APIs; Ruby extension exports, accepted values, errors, and
   socket behavior. [Additional SDK inventory](additional-sdks.inventory.json).
8. [Build and install settings](build-and-install.md) — Watchman-specific
   CMake settings and legacy configure options, generated runtime defaults,
   installation destinations, and artifact selection.
   [Build and install inventory](build-and-install.inventory.json).

The manifests are companion indexes; the Markdown chapters describe the
semantics. A manifest entry records `kind`, a public `name` or invocation/API
signature, applicable `versions`, and one or more `sources` with a snapshot
identifier, relative path, and line. Signatures can include argument placeholders
or defaults; they are reference labels rather than literal argv to execute.
The same environment variable or shared schema may occur in several chapters
because several interfaces consume it. Entry totals therefore are not counts of
unique behaviors or acceptance tests.

## Coverage and stability

Registry checks cover **45 modern command names and 34 legacy command names**;
all legacy names occur in the modern set. The modern total includes four typed
registrations in addition to the 41 `W_CMD_REG` registrations. It also includes
commands registered outside the command directory.

The executable option tables contain **22 modern and 18 legacy canonical long
options**, with short aliases indexed separately. Both snapshots have **19
expression spellings and 30 result-field names**, including macro-generated
timestamp fields. The capability inventory expands the `cmd-`, `term-`, and
`field-` families and separately lists explicit feature capabilities. A name's
presence in source does not establish its availability in every build.

Configuration coverage includes documented settings and source accessor keys,
including global, root-local, computed SCM families, backend, telemetry, and
test-only controls. The exported SDK and installed-script review covers the
source packages present in either snapshot. Native transport implementation
details and uninstalled utilities are labeled in their chapters.

Interpret entries according to their stability:

- **Documented public interfaces** describe the ordinary compatibility surface.
- **Public exports and source-visible options** can be callable without being
  documented or stable. Debug commands, test flags, and internal tuning knobs
  are retained and labeled so they cannot disappear from the inventory silently.
- **Platform or build gates** restrict whether an interface exists. Runtime
  capability negotiation remains authoritative for a particular daemon.
- **Opaque data** such as caller-supplied metadata, configured command arguments,
  or backend-provided maps has a declared container type rather than a finite
  vocabulary of every possible value.

Acceptance and effect are separate properties. The query parser accepts
`always_include_directories`, while the inspected modern source has no downstream
read of that flag. Similarly, CMake declares `WATCHMAN_BUILDINFO_OVERRIDE` without
a use site in the inspected snapshot. The relevant chapters retain these names
and identify the missing effect instead of inferring behavior from their names.

Vendored dependency APIs, private/package-private implementation members,
repository test harness internals, and generic build-system tools are outside
the Watchman public API. The chapters identify source-visible developer utilities
where they might otherwise be confused with installed product interfaces.

## Validation performed

The final reference has eight chapters and eight inventory files, plus this
index. The inventories contain **1,024 entries** and **996 distinct `(kind, name)`
pairs** across chapters. The difference reflects shared names described by more
than one interface owner, not missing deduplication within a chapter.

Checks performed for this revision:

- Parsed every inventory as JSON and checked within-chapter name uniqueness.
- Checked that each entry's claimed versions have corresponding source evidence.
- Checked all **1,684 inventory source locations** against the two snapshots for
  existing files and valid line numbers.
- Inspected **270 Markdown links**, checking local paths and section anchors,
  and checking pinned GitHub source paths and line ranges against the snapshots.
  This is not a claim that every external URL was fetched over HTTP.
- Independently extracted command registrations, executable long-option tables,
  expression registrations, and macro-expanded result fields for both snapshots.
  None were missing from the corresponding version's inventory.
- Compared literal typed configuration accessor keys against the configuration
  inventory: 79 names from the modern scan and 35 from the legacy scan, with no
  missing version-specific entries. Computed SCM settings were expanded into
  their 18 individual names separately.
- Reconciled Watchman-specific CMake declarations and legacy configure arguments
  with the build/install chapter.
- Checked Markdown table structure, new-file whitespace and conflict markers,
  and ran `git diff --check`.

These checks establish reference consistency and enumerated source coverage.
They do not prove that every semantic statement has been exercised or that a
particular build implements the union of all platform-gated interfaces.

## Using this report for acceptance tests

Choose a version and platform/build boundary before turning an entry into a
compatibility requirement. Give each required behavior a concrete observable
result: request acceptance or rejection, exact field type and presence,
stdout/stderr/status, path identity, side effect, or ordering constraint. Keep
argument defaults and negative cases beside the successful case.

Lifecycle assertions must observe intermediate results. A subscription test must
receive its acknowledgement and a subsequent change while stdin, the client,
and the daemon remain open. A persistence test must distinguish registrations
restored after restart from session-owned state that must disappear. A byte-path
test must traverse the public entrypoint, not only the internal protocol handler.
Each chapter lists further acceptance obligations.

Source coverage does not prove behavioral equivalence. Establish expected
behavior with the pinned upstream build and preserve independent protocol
fixtures. Run the same public scenarios against the Rust executable and packaged
artifact without wrappers that close input or buffer live output. Record source
revision, binary identity, host, results, and missing prerequisites separately.

## Remaining evidence boundaries

Some build-gated integrations refer to code outside these source snapshots.
The complete Manifold saved-state provider configuration and numeric defaults
in the external `XplatLoggerOptions` dependency cannot be established here;
their visible entrypoints and known fields are recorded in the relevant
chapters. Third-party inherited APIs are identified, rather than copied into
the Watchman API inventory.

Source inspection also does not determine which optional utilities an external
distributor packages, whether a particular package version is published, or
runtime timing on an untested operating system. Per-chapter `unresolved` lists
retain those distinctions. This report is a versioned source contract map, not
a compatibility certificate or a closed list of all behavior in other upstream
revisions and private integrations.
