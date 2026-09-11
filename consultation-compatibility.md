<consult>
  <request>
    # Consultation: finishing `watchman-rs` and proving drop-in replacement compatibility with upstream Watchman

    ## Background

    `watchman-rs` is a from-scratch Rust rewrite of Meta's [facebook/watchman](https://github.com/facebook/watchman) (C++). Upstream Watchman is effectively unmaintained for our purposes, so we are rebuilding it as a drop-in replacement: a `watchman` daemon and CLI binary that existing Watchman consumers (Unison's fsmonitor helper, Rust clients, and generic Watchman protocol users) can adopt without changing how they invoke or talk to Watchman.

    The workspace has four crates:

    - `crates/watchman` — the `watchman` daemon binary, its CLI, and diagnostics subcommands (`audit`, `diag`; `rage` is a Facebook-build-only legacy entry point).
    - `crates/watchman-client` — the standalone `watchman_client` Rust client API (the daemon crate temporarily re-exports it for a compatibility window).
    - `crates/serde_bser` — BSER v1/v2 encoding/decoding (the wire format) with serde support.
    - `crates/unison-fsmonitor` — a new V1 fsmonitor helper for Unison, preferring the Watchman daemon with a native-notification fallback.

    ## What we want from this consultation

    We want an independent assessment of **how to finish this project and how to be confident it is a drop-in replacement** for upstream Watchman. Specifically:

    1. **Gap audit.** Given the included code and docs, which Watchman protocol, CLI, configuration, state, and behavioral surfaces are most likely to still deviate from upstream in ways that break real drop-in consumers? Point at specific commands, flags, fields, clock semantics, capability names, error shapes, or filesystem-edge behaviors in the included sources.
    2. **Compatibility proof strategy.** We currently prove parity with a large differential test suite (`crates/watchman/tests/cpp_smoketest.rs`, ~16,000 lines, ~100 scenario tests) that runs the same scripted scenario against a real upstream C++ `watchman` binary and our Rust daemon and compares normalized snapshots. Is that the right approach to get from "mostly matching on covered scenarios" to "confidently drop-in"? What should be added — protocol corpus testing, more differential scenario classes, real-world consumer tests, fuzzing of BSER/JSON parsing, CLI argv/stdin parity cases, state-file round-trip compatibility, or something else?
    3. **Compatibility boundaries and scoping.** Which deviations are acceptable to declare as documented non-goals (e.g., multi-user sockets, group-sharing socket options, Windows named-pipe artifacts, crash-durable state), and which are NOT acceptable for any credible "drop-in replacement" claim (e.g., `watch-project` root resolution, `since`/`clock` semantics, query expression and field behavior, trigger semantics, cookie-based freshness, capabilities list, BSER framing)? Where is the line, and how should we document and enforce it?
    4. **Finishing plan.** An ordered, evidence-based plan for the remaining work: what to fix before first stable release, what can ship as documented limitations, and what verification gates must be green before making the compatibility claim publicly.

    ## Current state (verified facts)

    - All `cargo build/test/fmt/clippy` stable gates are green and run in CI on Linux/macOS/Windows build-and-test.
    - `TODO.md` is **stale** relative to reality: its sections 3–7 are unchecked, but the `unison-fsmonitor` crate is implemented and integrated, and a separate production-readiness effort (`.scratch/production-readiness/`) has resolved 7 of 10 tickets (bounded frames/lines/subscription delivery, disposable state handling, real-Unison acceptance stabilization, owner-only sockets, safe diagnostics), with 3 tickets remaining (lock/audit release dependencies, verify archives before publication, prove the documented launch path).
    - The differential parity suite covers roughly these scenario groups, each comparing normalized snapshots of Rust-daemon vs C++-daemon behavior: smoke/info/get-config/clock surfaces; watch/watch-project semantics (root files, canonicalization, admission via `.watchmanconfig`, absolute-root contract, invalid config, watched-root removal, ignore behavior, case changes); idle reaping; log/session surfaces; GC age-out; triggers (execution, definition/validation, since-env, contract surface, restart, deletion persistence, recrawl, overlap); capabilities; watcher runtime; subscriptions (delivery, state sync, drop state, VCS defer, validation, recrawl warning, disconnect cleanup, debug poison); query semantics (glob/path/suffix generators, dedup, name/match expressions, PCRE, type/size/existence expressions, option and expression validation, sha1hex content, fresh instances, named cursors, relative roots, recrawl warnings, force recrawl, request IDs, debug cookies); `find` command surface; fields contract; dirname depth; path churn; big payloads; permission denied; CLI parity (unknown-command pretty errors, request mode, JSON/BSER stdin, auto-spawn, short aliases, version flag, null command); daemon lifecycle (inetd mode, no-save-state restart/persistence variants); SCM integration (Mercurial queries/subscriptions/state notifications, saved-state config validation); and error surface shape.
    - The parity suite is CI-run on a dedicated Ubuntu job with an installed C++ Watchman binary; it is marked `#[ignore]` locally and needs `WATCHMAN_CPP_BIN`.
    - CLI compatibility behaviors are implemented and documented in `docs/cli.md`: upstream short aliases (`-U/-u/-o/-f`), null-command behavior, `--inetd` inherited listener, `--output-encoding` (json/bser/bser-v2; `bser-v1` rejected in request mode like upstream), `--server-encoding`, `--json-command`/`-j` stdin payloads, stringly-typed positional args, `--no-spawn`/`--no-local` local-client fallback for `query`/`find`/`version`/`list-capabilities`/`get-sockname`, and socket discovery via `--sockname`/`WATCHMAN_SOCK`/published discovery file/auto-spawn.
    - The Rust client (`watchman_client`) is a pure-Rust client API; `watchman` re-exports it during a migration window. It is NOT the upstream C++ client API, so C++ client consumers are only drop-in via the wire protocol, not via a C library.
    - `unison-fsmonitor` speaks Unison's V1 helper protocol on stdout and talks to the Watchman daemon; real-Unison `-repeat watch` acceptance tests exist (Linux/macOS CI).

    ## Documented scope decisions (constraints)

    - Owner-only single-user daemon: group/other/secondary-group socket sharing is unsupported and fails startup (upstream supports group-sharing knobs; this is a deliberate deviation).
    - Persisted protocol state (`--statefile`) is best-effort disposable convenience state: corrupt/unsupported files are skipped with a warning rather than blocking startup. Upstream treats saved state as more durable; we deliberately do not.
    - Windows is built and tested as a platform but has no release artifact yet; named-pipe paths are implemented but their end-to-end story is incomplete.
    - `rage` is intentionally not feature-parity; `watchman diag` is the supported shareable diagnostics command.
    - No release has been published yet as `watchman` (the binary name collides with upstream by design); releases are prepared via release-please/goreleaser + Homebrew tap.

    ## Known concerns / uncertainties

    - The differential suite compares *normalized snapshots*; normalization may mask divergences (e.g., whitespace, error message text, ordering of unordered maps) — we would like an opinion on what normalization is safe vs risky.
    - Upstream Watchman is a moving target that has not changed much recently; we target its 2024-era command surface (v2023.12.14.00 / similar), but we have not pinned and documented the exact upstream version our compatibility claim refers to.
    - Real consumers we care about: Unison (via `unison-fsmonitor`), Rust clients via `watchman_client`, and arbitrary third-party clients that speak the documented JSON/BSER protocol (e.g., Node/Python clients). We do not control those clients, so wire-compatibility of the *protocol* matters more than any specific client's happy path.
    - We are unsure whether byte-level state-file compatibility with upstream (same JSON schema, same fields) is a requirement for drop-in replacement, or whether treating state as disposable (documented deviation) is acceptable; the same question applies to the `.watchmanconfig` parsing rules and published socket discovery file format (`/run/watchman/<euid>-state.json`-style).

    ## What has already been attempted

    - Differential parity testing against the real C++ binary (described above) with retry/timeouts and normalization.
    - Protocol-surface and query-semantics test suites that run without the C++ binary (`protocol_surface.rs`, `query_semantics.rs`, `subscription_semantics.rs`, `daemon_lifecycle.rs`, `trigger_saved_state.rs`, `state_model.rs`, `persistence_state.rs`, `root_resolution.rs`, `scm_integration.rs`).
    - A production-readiness effort with a written launch contract (included as `.scratch/production-readiness/spec.md`).
    - Documentation of every CLI compatibility decision in `docs/cli.md` and platform support in the docs set.
  </request>

  <prompt>
    Act as a senior systems architect and code reviewer with deep familiarity with Meta's Watchman (facebook/watchman) internals: the BSER encoding, the watch/subscription/query command surface, cookie-based freshness, `since`/named-cursor clocks, triggers, saved state, and the `watchman` CLI's behavior. You are consulting for a small team finishing a Rust rewrite that must credibly replace upstream Watchman as a drop-in binary.

    Analyse the supplied request and repository context. Inspect the code rather than relying only on the requester's interpretation; cite file paths and symbols for concrete findings. The packed repository context contains the daemon, CLI, client, and BSER sources plus all documentation; the large differential test suite is summarized rather than fully included (its harness is excerpted at the end of the context).

    Your response must:

    1. State your understanding of the goal and what "drop-in replacement" should mean for this project, in operational terms (which consumers, which surfaces).
    2. Perform a compatibility-surface audit: list the Watchman wire-protocol commands, CLI flags, configuration keys, discovery files, state-file fields, and behavioral invariants you consider mandatory for drop-in compatibility, and for each say whether the included code appears to satisfy it (verified from code), plausibly satisfies it, or appears missing. Cite paths and symbols.
    3. Identify the highest-risk residual incompatibilities — ranked by likelihood of breaking a real consumer and by severity — and separate confirmed findings from hypotheses needing verification.
    4. Evaluate the current differential-testing strategy (cpp_smoketest) and recommend concrete additions or changes: what to normalize strictly vs loosely, which scenario classes are missing, whether a pinned upstream version should become part of the contract, and whether corpus/fuzz/CLI-parity/state-file-round-trip testing is worth the cost.
    5. Judge each documented scope decision (owner-only sockets, disposable state, Windows deferral, rage→diag) as acceptable, risky, or unacceptable for a drop-in claim, with reasoning.
    6. Give an ordered finishing plan: phases with exit criteria, naming the concrete gates (commands, CI jobs, artifacts) that must be green before the compatibility claim is published.
    7. Identify tests or verification steps needed that do not yet exist, and missing context that materially limits your confidence.

    Distinguish verified findings (traceable to included code) from speculation, and label speculation explicitly. Do not give generic advice where the supplied code supports a specific answer. Prefer a primary recommendation with alternatives considered, not a list of options without a pick.
  </prompt>

  <repository-summary>
    *Generated summary — labels [generated] where inferred.*

    ## Purpose

    Rust workspace reimplementing facebook/watchman as a drop-in daemon/CLI, plus a Rust client library, BSER codec, and a Unison fsmonitor helper. Target: credible v0.1.0 for trusted single-user Linux x86_64 and macOS x86_64/arm64 installs; Windows is build-and-test only.

    ## Layout

    - `crates/watchman` — daemon + CLI (`args.rs` CLI parsing, `protocol.rs` command dispatch/surface, `daemon.rs` lifecycle, `root.rs` watch-project/root resolution, `query.rs` query engine, `view.rs` file view/ignore rules, `trigger.rs` triggers, `cookie_sync.rs` freshness cookies, `persistence.rs`/`state.rs` saved state, `subscription.rs` unilateral delivery, `scm/` Mercurial/Git integration, `rage/` legacy diagnostics redirect, `diag.rs`/`audit.rs` support commands — diag/audit/rage/socket_perms excluded from this packet for size).
    - `crates/watchman-client` — `watchman_client` library: `Connector`, typed PDUs (`pdu.rs`), query expressions (`expr.rs`), typed fields (`fields.rs`).
    - `crates/serde_bser` — BSER v1/v2 codec (serde de/ser).
    - `crates/unison-fsmonitor` — Unison V1 helper (sources included in repository summary only in outline; not packed in full).

    ## Key entry points

    - Daemon: `crates/watchman/src/main.rs` → `args.rs` → `daemon.rs`; command dispatch in `crates/watchman/src/protocol.rs`.
    - Client: `crates/watchman-client/src/client.rs` (`Connector`, `Client`), types in `pdu.rs`/`expr.rs`/`fields.rs`.
    - Parity tests: `crates/watchman/tests/cpp_smoketest.rs` (ignored; requires `WATCHMAN_CPP_BIN`).
    - Non-parity suites: `protocol_surface.rs`, `query_semantics.rs`, `subscription_semantics.rs`, `daemon_lifecycle.rs`, `trigger_saved_state.rs`, `root_resolution.rs`, `state_model.rs`, `persistence_state.rs`, `scm_integration.rs`, `client_compat.rs`, `config_access.rs`, `diag_cli.rs`, `windows_named_pipe.rs`, platform watcher tests.

    ## Build/test commands

    ```sh
    mise exec -- cargo build --workspace
    mise exec -- cargo test --workspace
    mise exec -- cargo fmt --check
    mise exec -- cargo clippy --workspace --all-targets -- -D warnings
    # Upstream parity (needs a real C++ watchman):
    WATCHMAN_CPP_BIN="$(command -v watchman)" \
      mise exec -- cargo test -p watchman --test cpp_smoketest -- --ignored
    ```

    ## Status

    - Stable gates green in CI (Linux/macOS/Windows build-and-test; Linux parity job).
    - `TODO.md` sections 3–7 stale; production-readiness effort 7/10 resolved (see `.scratch/production-readiness/spec.md`).
    - No v0.1.0 published yet; release automation prepared (release-please, goreleaser, Homebrew tap).
  </repository-summary>

  <context>
    The following repository context was generated with Repomix (XML style), from the repository root. Excluded for size: `diag.rs`, `audit.rs`, `rage/`, `socket_perms.rs`, test-support modules, lockfiles, and the full text of `cpp_smoketest.rs` (excerpted and summarized separately below). File paths are repository-relative.

This file is a merged representation of a subset of the codebase, containing specifically included files and files not matching ignore patterns, combined into a single document by Repomix.

<file_summary>
This section contains a summary of this file.

<purpose>
This file contains a packed representation of a subset of the repository's contents that is considered the most important context.
It is designed to be easily consumable by AI systems for analysis, code review,
or other automated processes.
</purpose>

<file_format>
The content is organized as follows:
1. This summary section
2. Repository information
3. Directory structure
4. Repository files (if enabled)
5. Multiple file entries, each consisting of:
  - File path as an attribute
  - Full contents of the file
</file_format>

<usage_guidelines>
- This file should be treated as read-only. Any changes should be made to the
  original repository files, not this packed version.
- When processing this file, use the file path to distinguish
  between different files in the repository.
- Be aware that this file may contain sensitive information. Handle it with
  the same level of security as you would the original repository.
</usage_guidelines>

<notes>
- Some files may have been excluded based on .gitignore rules and Repomix's configuration
- Binary files are not included in this packed representation. Please refer to the Repository Structure section for a complete list of file paths, including binary files
- Only files matching these patterns are included: Cargo.toml, crates/*/Cargo.toml, README.md, PLAN.md, TODO.md, docs/**, .scratch/production-readiness/spec.md, .scratch/production-readiness/map.md, .scratch/production-readiness/issues/**, crates/watchman/src/**, crates/watchman-client/src/**, crates/serde_bser/src/**
- Files matching these patterns are excluded: crates/watchman/src/rage/**, crates/watchman/src/diag.rs, crates/watchman/src/audit.rs, crates/watchman/src/socket_perms.rs, crates/watchman-client/src/test_support.rs, crates/watchman/src/test_support.rs
- Files matching patterns in .gitignore are excluded
- Files matching default ignore patterns are excluded
- Files are sorted by Git change count (files with more changes are at the bottom)
</notes>

</file_summary>

<directory_structure>
.scratch/
  production-readiness/
    issues/
      01-bound-daemon-request-frames.md
      02-bound-helper-protocol-input.md
      03-bound-subscription-delivery.md
      04-ignore-unusable-convenience-state.md
      05-stabilize-real-unison-acceptance.md
      06-enforce-owner-only-runtime-sockets.md
      07-make-diagnostics-safe-to-share.md
      08-lock-and-audit-release-dependencies.md
      09-verify-archives-before-publication.md
      10-prove-the-documented-launch-path.md
    map.md
    spec.md
crates/
  serde_bser/
    src/
      de/
        bunser.rs
        map.rs
        mod.rs
        read.rs
        reentrant.rs
        seq.rs
        template.rs
        test.rs
        variant.rs
      ser/
        count_write.rs
        mod.rs
        test.rs
      bytestring.rs
      errors.rs
      header.rs
      lib.rs
      value.rs
    Cargo.toml
  unison-fsmonitor/
    Cargo.toml
  watchman/
    src/
      scm/
        git.rs
        mercurial.rs
        mod.rs
      args.rs
      config.rs
      cookie_sync.rs
      daemon.rs
      debug_cmds.rs
      delegate.rs
      fs_detect.rs
      lib.rs
      logging.rs
      main.rs
      named_pipe.rs
      persistence.rs
      poison.rs
      process_lock.rs
      protocol.rs
      query.rs
      root.rs
      saved_state.rs
      session.rs
      signals.rs
      state.rs
      subscription.rs
      trigger.rs
      view.rs
      watcher_fsevents.rs
      watcher_linux.rs
      watcher.rs
    Cargo.toml
  watchman-client/
    src/
      transport/
        mod.rs
        unix.rs
        windows.rs
      client.rs
      expr.rs
      fields.rs
      lib.rs
      named_pipe.rs
      pdu.rs
    Cargo.toml
docs/
  api.md
  architecture.md
  cli.md
  configuration.md
  development.md
  getting-started.md
  index.md
  testing.md
  troubleshooting.md
Cargo.toml
PLAN.md
README.md
TODO.md
</directory_structure>

<files>
This section contains the contents of the repository's files.

<file path=".scratch/production-readiness/issues/08-lock-and-audit-release-dependencies.md">
# 08 — Lock and audit release dependencies

**What to build:** Release builds resolve the committed dependency set and fail when that set contains a known RustSec vulnerability.

**Blocked by:** None — can start immediately.

**Status:** ready-for-agent

- [ ] `Cargo.lock` is committed, normal CI and release builds use locked resolution, and a clean checkout proves the lockfile is sufficient.
- [ ] CI runs one RustSec advisory check and fails on vulnerability advisories; severity policy, advisory-database governance, unmaintained-crate policy, and the StructOpt migration are deferred.
</file>

<file path=".scratch/production-readiness/issues/09-verify-archives-before-publication.md">
# 09 — Verify archives before publication

**What to build:** The release workflow checks the exact archives it built before uploading assets or updating Homebrew, so users never receive bytes that skipped the repository's verifier.

**Blocked by:** 08 — Lock and audit release dependencies.

**Status:** ready-for-agent

- [ ] The tagged commit builds archives and checksums with locked dependencies, then runs the existing archive verifier before any GitHub asset upload or Homebrew update.
- [ ] Verification checks the license and both binaries in every archive, runs both binaries for the host-native archive, and a non-publishing workflow test or dry run proves the ordering.
</file>

<file path=".scratch/production-readiness/issues/10-prove-the-documented-launch-path.md">
# 10 — Prove the documented launch path

**What to build:** A new Linux or macOS user can follow the launch documentation from a clean checkout or verified archive to start the owner-only daemon, use `unison-fsmonitor`, collect safe diagnostics, and recover by stopping the daemon or deleting optional state.

**Blocked by:** 01 — Bound daemon request frames; 02 — Bound helper protocol input; 03 — Bound subscription delivery; 04 — Ignore unusable convenience state; 05 — Stabilize real-Unison acceptance; 06 — Enforce owner-only runtime sockets; 07 — Make diagnostics safe to share; 08 — Lock and audit release dependencies; 09 — Verify archives before publication.

**Status:** ready-for-agent

- [ ] The documented clean-checkout gate passes build, format, Clippy, doctests, workspace tests, and real-Unison acceptance in native and Watchman modes on supported CI hosts.
- [ ] The quick start and troubleshooting path use `diag`, state that only the latest release is supported, accurately describe Linux x86_64 and macOS x86_64/arm64 artifacts, and include concise stop, uninstall or downgrade, and optional-state removal steps.
- [ ] A clean supported host follows the documented archive smoke path successfully for both `watchman` and `unison-fsmonitor`.
</file>

<file path="crates/serde_bser/src/de/bunser.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Internal stateless code for handling BSER deserialization.

use anyhow::Context as _;
use byteorder::ByteOrder;
use byteorder::NativeEndian;

use crate::de::read::DeRead;
use crate::de::read::Reference;
use crate::errors::*;
use crate::header::*;

#[derive(Debug)]
pub struct Bunser<R> {
    read: R,
    scratch: Vec<u8>,
}

pub struct PduInfo {
    pub bser_capabilities: u32,
    pub len: i64,
    pub start: i64,
}

impl<'de, R> Bunser<R>
where
    R: DeRead<'de>,
{
    pub fn new(read: R) -> Self {
        Bunser {
            read,
            scratch: Vec::with_capacity(128),
        }
    }

    /// Read the PDU off the stream. This should be called in the beginning.
    pub fn read_pdu(&mut self) -> Result<PduInfo> {
        {
            let magic = self.read_bytes(2)?;
            if magic.get_ref() != &EMPTY_HEADER[..2] {
                return Err(Error::DeInvalidMagic {
                    magic: Vec::from(magic.get_ref()),
                });
            }
        }
        let bser_capabilities = self
            .read
            .next_u32(&mut self.scratch)
            .map_err(Error::de_reader_error)?;
        let len = self.check_next_int()?;
        let start = self.read_count();
        Ok(PduInfo {
            bser_capabilities,
            len,
            start,
        })
    }

    pub fn read_count(&self) -> i64 {
        self.read.read_count() as i64
    }

    pub fn end(&self, pdu_info: &PduInfo) -> Result<()> {
        let expected = (pdu_info.start + pdu_info.len) as usize;
        if self.read.read_count() != expected {
            return Err(Error::DeEof {
                expected,
                read: self.read.read_count(),
            });
        }
        Ok(())
    }

    #[inline]
    pub fn peek(&mut self) -> Result<u8> {
        self.read.peek().map_err(Error::de_reader_error)
    }

    #[inline]
    pub fn discard(&mut self) {
        self.read.discard();
    }

    /// Return a borrowed or copied version of the next n bytes.
    #[inline]
    pub fn read_bytes<'s>(&'s mut self, len: i64) -> Result<Reference<'de, 's, [u8]>> {
        let len = len as usize;
        self.read
            .next_bytes(len, &mut self.scratch)
            .map_err(Error::de_reader_error)
    }

    /// Return the next i8 value. This assumes the caller already knows the next
    /// value is an i8.
    pub fn next_i8(&mut self) -> Result<i8> {
        self.read.discard();
        let bytes = self
            .read_bytes(1)
            .context("error while reading i8")
            .map_err(Error::de_reader_error)?
            .get_ref();
        Ok(bytes[0] as i8)
    }

    /// Return the next i16 value. This assumes the caller already knows the
    /// next value is an i16.
    pub fn next_i16(&mut self) -> Result<i16> {
        self.read.discard();
        let bytes = self
            .read_bytes(2)
            .context("error while reading i16")
            .map_err(Error::de_reader_error)?
            .get_ref();
        Ok(NativeEndian::read_i16(bytes))
    }

    /// Return the next i32 value. This assumes the caller already knows the
    /// next value is an i32.
    pub fn next_i32(&mut self) -> Result<i32> {
        self.read.discard();
        let bytes = self
            .read_bytes(4)
            .context("error while reading i32")
            .map_err(Error::de_reader_error)?
            .get_ref();
        Ok(NativeEndian::read_i32(bytes))
    }

    /// Return the next i64 value. This assumes the caller already knows the
    /// next value is an i64.
    pub fn next_i64(&mut self) -> Result<i64> {
        self.read.discard();
        let bytes = self
            .read_bytes(8)
            .context("error while reading i64")
            .map_err(Error::de_reader_error)?
            .get_ref();
        Ok(NativeEndian::read_i64(bytes))
    }

    /// Check and return the next integer value. Errors out if the next value is
    /// not actually an int.
    pub fn check_next_int(&mut self) -> Result<i64> {
        let value = match self.peek()? {
            BSER_INT8 => self.next_i8()? as i64,
            BSER_INT16 => self.next_i16()? as i64,
            BSER_INT32 => self.next_i32()? as i64,
            BSER_INT64 => self.next_i64()?,
            ch => {
                return Err(Error::DeInvalidStartByte {
                    kind: "integer".into(),
                    byte: ch,
                });
            }
        };

        Ok(value)
    }

    pub fn next_f64(&mut self) -> Result<f64> {
        self.read.discard();
        let bytes = self
            .read_bytes(8)
            .context("error while reading f64")
            .map_err(Error::de_reader_error)?
            .get_ref();
        Ok(NativeEndian::read_f64(bytes))
    }
}
</file>

<file path="crates/serde_bser/src/de/map.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use serde::de;
use serde::forward_to_deserialize_any;

use super::Deserializer;
use super::read::DeRead;
use super::reentrant::ReentrantGuard;
use crate::errors::*;
use crate::header::*;

pub struct MapAccess<'a, R> {
    de: &'a mut Deserializer<R>,
    remaining: usize,
}

impl<'a, 'de, R> MapAccess<'a, R>
where
    R: 'a + DeRead<'de>,
{
    /// Create a new `MapAccess`.
    ///
    /// `_guard` makes sure the caller is accounting for the recursion limit.
    pub fn new(de: &'a mut Deserializer<R>, nitems: usize, _guard: &ReentrantGuard) -> Self {
        MapAccess {
            de,
            remaining: nitems,
        }
    }
}

impl<'a, 'de, R> de::MapAccess<'de> for MapAccess<'a, R>
where
    R: 'a + DeRead<'de>,
{
    type Error = Error;

    fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>>
    where
        K: de::DeserializeSeed<'de>,
    {
        if self.remaining == 0 {
            Ok(None)
        } else {
            self.remaining -= 1;
            let key = seed.deserialize(MapKey { de: &mut *self.de })?;
            Ok(Some(key))
        }
    }

    fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value>
    where
        V: de::DeserializeSeed<'de>,
    {
        seed.deserialize(&mut *self.de)
    }
}

/// A deserializer that is specialized to deal with map keys. Specifically, map keys are always
/// strings.
struct MapKey<'a, R> {
    de: &'a mut Deserializer<R>,
}

impl<'a, 'de, R> de::Deserializer<'de> for MapKey<'a, R>
where
    R: DeRead<'de>,
{
    type Error = Error;

    #[inline]
    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        match self.de.bunser.peek()? {
            // Both bytestrings and UTF-8 strings are treated as Unicode strings, since field
            // identifiers must be Unicode strings.
            BSER_BYTESTRING | BSER_UTF8STRING => self.de.visit_utf8string(visitor),
            other => Err(Error::DeInvalidStartByte {
                kind: "map key".into(),
                byte: other,
            }),
        }
    }

    #[inline]
    fn deserialize_option<V>(self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        // Map keys cannot be null.
        visitor.visit_some(self)
    }

    #[inline]
    fn deserialize_newtype_struct<V>(self, _name: &'static str, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        visitor.visit_newtype_struct(self)
    }

    #[inline]
    fn deserialize_enum<V>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        self.de.deserialize_enum(name, variants, visitor)
    }

    #[inline]
    fn deserialize_bytes<V>(self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        self.de.deserialize_bytes(visitor)
    }

    #[inline]
    fn deserialize_byte_buf<V>(self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        self.de.deserialize_bytes(visitor)
    }

    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 u8 u16 u32 u64 f32 f64 char str string unit unit_struct
        seq tuple tuple_struct map struct identifier ignored_any
    }
}
</file>

<file path="crates/serde_bser/src/de/reentrant.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Module to handle reentrant/recursion limits while deserializing.

use std::cell::Cell;
use std::rc::Rc;

use crate::errors::*;

/// Sets a limit on the amount of recursion during deserialization. This does
/// not do any synchronization -- it is intended purely for single-threaded use.
pub struct ReentrantLimit(Rc<Cell<usize>>);

impl ReentrantLimit {
    /// Create a new reentrant limit.
    pub fn new(limit: usize) -> Self {
        ReentrantLimit(Rc::new(Cell::new(limit)))
    }

    /// Try to decrease the limit by 1. Return an RAII guard that when freed
    /// will increase the limit by 1.
    pub fn acquire<S: Into<String>>(&mut self, kind: S) -> Result<ReentrantGuard> {
        if self.0.get() == 0 {
            return Err(Error::DeRecursionLimitExceeded { kind: kind.into() });
        }
        self.0.set(self.0.get() - 1);
        Ok(ReentrantGuard(self.0.clone()))
    }
}

/// RAII guard for reentrant limits.
pub struct ReentrantGuard(Rc<Cell<usize>>);

impl Drop for ReentrantGuard {
    fn drop(&mut self) {
        self.0.set(self.0.get() + 1);
    }
}
</file>

<file path="crates/serde_bser/src/de/seq.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use serde::de;

use super::Deserializer;
use super::read::DeRead;
use super::reentrant::ReentrantGuard;
use crate::errors::*;

pub struct SeqAccess<'a, R> {
    de: &'a mut Deserializer<R>,
    remaining: usize,
}

impl<'a, 'de, R> SeqAccess<'a, R>
where
    R: 'a + DeRead<'de>,
{
    /// Create a new `MapAccess`.
    ///
    /// `_guard` makes sure the caller is accounting for the recursion limit.
    pub fn new(de: &'a mut Deserializer<R>, nitems: usize, _guard: &ReentrantGuard) -> Self {
        SeqAccess {
            de,
            remaining: nitems,
        }
    }
}

impl<'a, 'de, R> de::SeqAccess<'de> for SeqAccess<'a, R>
where
    R: 'a + DeRead<'de>,
{
    type Error = Error;

    fn next_element_seed<T>(&mut self, seed: T) -> Result<Option<T::Value>>
    where
        T: de::DeserializeSeed<'de>,
    {
        if self.remaining == 0 {
            Ok(None)
        } else {
            self.remaining -= 1;
            let value = seed.deserialize(&mut *self.de)?;
            Ok(Some(value))
        }
    }
}
</file>

<file path="crates/serde_bser/src/de/template.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::borrow::Cow;
use std::rc::Rc;

use serde::Deserialize;
use serde::de;
use serde::forward_to_deserialize_any;

use super::Deserializer;
use super::read::DeRead;
use super::reentrant::ReentrantGuard;
use crate::errors::*;
use crate::header::*;

// This is ugly because #[serde(borrow)] can't be used with collections directly
// at the moment. See
// https://github.com/serde-rs/serde/issues/914#issuecomment-298801226 for more.
// Note that keys are always ASCII, so treating them as str is fine, even if they're
// serialized as BSER_BYTESTRING instances. (These keys are used as struct field
// identifiers, which are Unicode strings so can't be directly matched up with
// bytestrings.)
#[derive(Clone, Debug, Deserialize)]
pub struct Key<'a>(#[serde(borrow)] Cow<'a, str>);

/// A BSER template is logically an array of objects, all with the same or
/// similar keys.
///
/// A template is serialized as
/// `<BSER_TEMPLATE><BSER_ARRAY of keys><number of objects><object 1 values><object 2 values>...`
///
/// and gets deserialized as
///
/// ```text
/// [
///    {key1: obj1_value1, key2: obj1_value2, ...},
///    {key2: obj2_value1, key2: obj2_value2, ...},
///    ...
/// ]
/// ```
///
/// The special value BSER_SKIP is used if a particular object doesn't have a
/// key.
pub struct Template<'a, 'de, R> {
    de: &'a mut Deserializer<R>,
    keys: Rc<Vec<Key<'de>>>,
    remaining: usize,
}

impl<'a, 'de, R: 'a> Template<'a, 'de, R> {
    /// Create a new `Template`.
    ///
    /// `_guard` makes sure the caller is accounting for the recursion limit.
    pub fn new(
        de: &'a mut Deserializer<R>,
        keys: Vec<Key<'de>>,
        nitems: usize,
        _guard: &ReentrantGuard,
    ) -> Self {
        Template {
            de,
            keys: Rc::new(keys),
            remaining: nitems,
        }
    }
}

impl<'a, 'de, R> de::SeqAccess<'de> for Template<'a, 'de, R>
where
    R: 'a + DeRead<'de>,
{
    type Error = Error;

    fn next_element_seed<T>(&mut self, seed: T) -> Result<Option<T::Value>>
    where
        T: de::DeserializeSeed<'de>,
    {
        if self.remaining == 0 {
            Ok(None)
        } else {
            self.remaining -= 1;
            let obj_de = ObjectDeserializer {
                de: &mut *self.de,
                keys: self.keys.clone(),
            };
            let value = seed.deserialize(obj_de)?;
            Ok(Some(value))
        }
    }
}

struct ObjectDeserializer<'a, 'de, R> {
    de: &'a mut Deserializer<R>,
    keys: Rc<Vec<Key<'de>>>,
}

impl<'a, 'de, R> de::Deserializer<'de> for ObjectDeserializer<'a, 'de, R>
where
    R: 'a + DeRead<'de>,
{
    type Error = Error;

    #[inline]
    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        visitor.visit_map(TemplateObject::new(&mut *self.de, self.keys))
    }

    #[inline]
    fn deserialize_newtype_struct<V>(self, _name: &'static str, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        // This is e.g. E(T). Ignore the E.
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_enum<V>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        visitor.visit_map(TemplateObject::new(&mut *self.de, self.keys))
    }

    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 u8 u16 u32 u64 f32 f64 char str string bytes
        byte_buf unit unit_struct seq tuple tuple_struct map struct identifier
        ignored_any option
    }
}

struct TemplateObject<'a, 'de, R> {
    de: &'a mut Deserializer<R>,
    keys: Rc<Vec<Key<'de>>>,
    cur: usize,
}

impl<'a, 'de, R> TemplateObject<'a, 'de, R>
where
    R: 'a + DeRead<'de>,
{
    fn new(de: &'a mut Deserializer<R>, keys: Rc<Vec<Key<'de>>>) -> Self {
        TemplateObject { de, keys, cur: 0 }
    }
}

impl<'a, 'de, R> de::MapAccess<'de> for TemplateObject<'a, 'de, R>
where
    R: 'a + DeRead<'de>,
{
    type Error = Error;

    fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>>
    where
        K: de::DeserializeSeed<'de>,
    {
        if self.cur == self.keys.len() {
            Ok(None)
        } else {
            let cur = self.cur;
            self.cur += 1;
            let obj_de = KeyDeserializer {
                key: &self.keys[cur],
            };
            let value = seed.deserialize(obj_de)?;
            Ok(Some(value))
        }
    }

    fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value>
    where
        V: de::DeserializeSeed<'de>,
    {
        seed.deserialize(ValueDeserializer { de: &mut *self.de })
    }
}

struct KeyDeserializer<'a, 'de> {
    key: &'a Key<'de>,
}

impl<'a, 'de: 'a> de::Deserializer<'de> for KeyDeserializer<'a, 'de> {
    type Error = Error;

    #[inline]
    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        match self.key.0 {
            Cow::Borrowed(s) => visitor.visit_borrowed_str(s),
            Cow::Owned(ref s) => visitor.visit_str(s),
        }
    }

    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 u8 u16 u32 u64 f32 f64 char str string bytes
        byte_buf unit unit_struct seq tuple tuple_struct map struct identifier
        ignored_any option enum newtype_struct
    }
}

struct ValueDeserializer<'a, R> {
    de: &'a mut Deserializer<R>,
}

impl<'a, 'de, R> de::Deserializer<'de> for ValueDeserializer<'a, R>
where
    R: 'a + DeRead<'de>,
{
    type Error = Error;

    #[inline]
    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        // The only new thing here compared to the main Deserializer is that it
        // is possible to skip this value with BSER_SKIP.
        match self.de.bunser.peek()? {
            BSER_SKIP => {
                self.de.bunser.discard();
                visitor.visit_none()
            }
            _ => self.de.deserialize_any(visitor),
        }
    }

    /// Parse a BSER_SKIP or a null as a None, and anything else as a
    /// `Some(...)`.
    #[inline]
    fn deserialize_option<V>(self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        match self.de.bunser.peek()? {
            BSER_SKIP | BSER_NULL => {
                self.de.bunser.discard();
                visitor.visit_none()
            }
            _ => visitor.visit_some(self),
        }
    }

    #[inline]
    fn deserialize_newtype_struct<V>(self, _name: &str, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        // This is e.g. E(T). Ignore the E.
        visitor.visit_newtype_struct(self)
    }

    // TODO: do we also need to do enum here?

    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 u8 u16 u32 u64 f32 f64 char str string bytes
        byte_buf unit unit_struct seq tuple tuple_struct map struct identifier
        ignored_any enum
    }
}
</file>

<file path="crates/serde_bser/src/de/variant.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use serde::de;

use super::Deserializer;
use super::read::DeRead;
use super::reentrant::ReentrantGuard;
use crate::errors::*;

macro_rules! impl_enum_access {
    ($type:ident) => {
        impl<'a, 'de, R> de::EnumAccess<'de> for $type<'a, R>
        where
            R: 'a + DeRead<'de>,
        {
            type Error = Error;
            type Variant = Self;

            fn variant_seed<V>(self, seed: V) -> Result<(V::Value, Self)>
            where
                V: de::DeserializeSeed<'de>,
            {
                let val = seed.deserialize(&mut *self.de)?;
                Ok((val, self))
            }
        }
    };
}

/// Deserialize access for unit, struct and tuple variants.
pub struct VariantAccess<'a, R> {
    de: &'a mut Deserializer<R>,
}

impl<'a, 'de, R> VariantAccess<'a, R>
where
    R: 'a + DeRead<'de>,
{
    /// Create a new `VariantAccess`.
    ///
    /// `_guard` makes sure the caller is accounting for the recursion limit.
    pub fn new(de: &'a mut Deserializer<R>, _guard: &ReentrantGuard) -> Self {
        VariantAccess { de }
    }
}

impl_enum_access!(VariantAccess);

impl<'a, 'de, R> de::VariantAccess<'de> for VariantAccess<'a, R>
where
    R: 'a + DeRead<'de>,
{
    type Error = Error;

    fn unit_variant(self) -> Result<()> {
        de::Deserialize::deserialize(self.de)
    }

    fn newtype_variant_seed<T>(self, seed: T) -> Result<T::Value>
    where
        T: de::DeserializeSeed<'de>,
    {
        seed.deserialize(self.de)
    }

    fn tuple_variant<V>(self, _len: usize, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        de::Deserializer::deserialize_any(self.de, visitor)
    }

    fn struct_variant<V>(self, _fields: &'static [&'static str], visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        de::Deserializer::deserialize_any(self.de, visitor)
    }
}

/// Deserialize access for plain unit variants.
pub struct UnitVariantAccess<'a, R> {
    de: &'a mut Deserializer<R>,
}

impl<'a, 'de, R> UnitVariantAccess<'a, R>
where
    R: 'a + DeRead<'de>,
{
    pub fn new(de: &'a mut Deserializer<R>) -> Self {
        UnitVariantAccess { de }
    }
}

impl_enum_access!(UnitVariantAccess);

impl<'a, 'de, R> de::VariantAccess<'de> for UnitVariantAccess<'a, R>
where
    R: 'a + DeRead<'de>,
{
    type Error = Error;

    fn unit_variant(self) -> Result<()> {
        Ok(())
    }

    fn newtype_variant_seed<T>(self, _seed: T) -> Result<T::Value>
    where
        T: de::DeserializeSeed<'de>,
    {
        Err(de::Error::invalid_type(
            de::Unexpected::UnitVariant,
            &"newtype variant",
        ))
    }

    fn tuple_variant<V>(self, _len: usize, _visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        Err(de::Error::invalid_type(
            de::Unexpected::UnitVariant,
            &"tuple variant",
        ))
    }

    fn struct_variant<V>(self, _fields: &'static [&'static str], _visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        Err(de::Error::invalid_type(
            de::Unexpected::UnitVariant,
            &"struct variant",
        ))
    }
}
</file>

<file path="crates/serde_bser/src/ser/count_write.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io;
use std::io::Write;

/// A writer that counts how many bytes were written.
pub struct CountWrite {
    count: usize,
}

impl CountWrite {
    pub fn new() -> Self {
        CountWrite { count: 0 }
    }

    #[inline]
    pub fn count(&self) -> usize {
        self.count
    }
}

impl Write for CountWrite {
    #[inline]
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.count += buf.len();
        Ok(buf.len())
    }

    #[inline]
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
</file>

<file path="crates/serde_bser/src/bytestring.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::ffi::OsString;
use std::fmt::Write;
use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;

/// The ByteString type represents values encoded using BSER_BYTESTRING.
/// The purpose of this encoding is to represent bytestrings with an arbitrary
/// encoding.
///
/// In practice, as used by watchman, bytestrings have the filesystem encoding
/// on posix systems (which is usually utf8 on linux, guaranteed utf8 on macos)
/// and when they appear as file names in file results are guaranteed to be utf8
/// on Windows systems.
///
/// When it comes to interoperating with Rust code, ByteString is nominally
/// equivalent to `OsString`/`PathBuf` and is convertible to and from those values.
///
/// It is worth noting that on Windows sytems the conversion from ByteString to OsString is
/// potentially lossy: while convention is that bytestring holds utf8 in the common case in
/// watchman, that isn't enforced by its serializer and we may potentially encounter an error
/// during conversion.  Converting from OsString to ByteString can potentially fail on windows
/// because Watchman and thus ByteString doesn't have a way to represent the poorly formed
/// surrogate pairs that Windows allows in its filenames.

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(transparent)]
pub struct ByteString(#[serde(with = "serde_bytes")] Vec<u8>);

impl std::fmt::Debug for ByteString {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> Result<(), std::fmt::Error> {
        let escaped = self.as_escaped_string();
        write!(fmt, "\"{}\"", escaped.escape_debug())
    }
}

impl std::fmt::Display for ByteString {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> Result<(), std::fmt::Error> {
        let escaped = self.as_escaped_string();
        write!(fmt, "\"{}\"", escaped.escape_default())
    }
}

impl std::ops::Deref for ByteString {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl std::ops::DerefMut for ByteString {
    fn deref_mut(&mut self) -> &mut [u8] {
        &mut self.0
    }
}

impl ByteString {
    /// Returns the raw bytes as a slice.
    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_slice()
    }

    /// Consumes ByteString yielding bytes.
    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }

    /// Returns a version of the bytestring encoded as a mostly-utf-8
    /// string, with invalid sequences escaped using `\xXX` hex notation.
    /// This is for diagnostic and display purposes.
    pub fn as_escaped_string(&self) -> String {
        let mut input = self.0.as_slice();
        let mut output = String::new();

        loop {
            match ::std::str::from_utf8(input) {
                Ok(valid) => {
                    output.push_str(valid);
                    break;
                }
                Err(error) => {
                    let (valid, after_valid) = input.split_at(error.valid_up_to());
                    unsafe { output.push_str(::std::str::from_utf8_unchecked(valid)) }

                    if let Some(invalid_sequence_length) = error.error_len() {
                        for b in &after_valid[..invalid_sequence_length] {
                            write!(output, "\\x{:x}", b).unwrap();
                        }
                        input = &after_valid[invalid_sequence_length..];
                    } else {
                        break;
                    }
                }
            }
        }

        output
    }
}

/// Guaranteed conversion from an owned byte vector to a ByteString
impl From<Vec<u8>> for ByteString {
    fn from(vec: Vec<u8>) -> Self {
        Self(vec)
    }
}

/// Guaranteed conversion from a UTF-8 string to a ByteString
impl From<String> for ByteString {
    fn from(s: String) -> Self {
        Self(s.into_bytes())
    }
}

impl From<&str> for ByteString {
    fn from(s: &str) -> Self {
        Self(s.as_bytes().to_vec())
    }
}

/// Attempt to convert a ByteString into a UTF-8 String
impl TryInto<String> for ByteString {
    type Error = std::string::FromUtf8Error;

    fn try_into(self) -> Result<String, Self::Error> {
        String::from_utf8(self.0)
    }
}

/// Conversion to OsString is guaranteed to succeed on unix systems
/// but can potentially fail on Windows systems.
impl TryInto<OsString> for ByteString {
    type Error = std::string::FromUtf8Error;

    #[cfg(unix)]
    fn try_into(self) -> Result<OsString, Self::Error> {
        Ok(std::os::unix::ffi::OsStringExt::from_vec(self.0))
    }

    #[cfg(windows)]
    fn try_into(self) -> Result<OsString, Self::Error> {
        let s = String::from_utf8(self.0)?;
        Ok(s.into())
    }
}

/// Conversion to PathBuf is subject to the same rules as conversion
/// to OsString
impl TryInto<PathBuf> for ByteString {
    type Error = std::string::FromUtf8Error;

    fn try_into(self) -> Result<PathBuf, Self::Error> {
        let os: OsString = self.try_into()?;
        Ok(os.into())
    }
}

/// Conversion from OsString -> ByteString is guaranteed to succeed on unix
/// systems but can potentially fail on Windows systems.
impl TryInto<ByteString> for OsString {
    type Error = &'static str;

    #[cfg(unix)]
    fn try_into(self) -> Result<ByteString, Self::Error> {
        Ok(ByteString(std::os::unix::ffi::OsStringExt::into_vec(self)))
    }

    #[cfg(windows)]
    fn try_into(self) -> Result<ByteString, Self::Error> {
        let s = self
            .into_string()
            .map_err(|_| "OsString is not representible as UTF-8")?;
        Ok(ByteString(s.into_bytes()))
    }
}

/// Conversion from PathBuf -> ByteString is subject to the same rules
/// as conversion from OsString
impl TryInto<ByteString> for PathBuf {
    type Error = &'static str;

    fn try_into(self) -> Result<ByteString, Self::Error> {
        self.into_os_string().try_into()
    }
}

#[cfg(test)]
mod tests {
    use super::ByteString;
    use crate::from_slice;
    use crate::ser::serialize;

    #[test]
    fn test_serde() {
        let bs = ByteString::from(vec![1, 2, 3, 4]);

        let out = serialize(Vec::<u8>::new(), &bs).unwrap();
        assert_eq!(
            out,
            b"\x00\x02\x00\x00\x00\x00\x03\x07\x02\x03\x04\x01\x02\x03\x04"
        );

        let got: ByteString = from_slice(&out).unwrap();
        assert_eq!(bs, got);
    }
}
</file>

<file path="crates/serde_bser/src/value.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::HashMap;
use std::path::PathBuf;

use serde::Serialize;
use serde::de::Deserialize;
use serde::de::MapAccess;
use serde::de::SeqAccess;
use serde::de::Visitor;

use crate::bytestring::ByteString;

/// The Value type is used in cases where the schema is not known statically.
/// As used in Watchman's protocol, this allows encoding arbitrary metadata
/// that can be passed through the system by eg: the `state-enter` command,
/// or returned from a saved state storage engine.
/// The values are conceptually equivalent to json values, with the notable
/// difference that BSER can represent a binary byte string value.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Array(Vec<Value>),
    Object(HashMap<String, Value>),
    ByteString(ByteString),
    Integer(i64),
    Real(f64),
    Bool(bool),
    Null,
    Utf8String(String),
}

impl From<Vec<Value>> for Value {
    fn from(v: Vec<Value>) -> Self {
        Self::Array(v)
    }
}

impl From<HashMap<String, Value>> for Value {
    fn from(v: HashMap<String, Value>) -> Self {
        Self::Object(v)
    }
}

impl From<bool> for Value {
    fn from(v: bool) -> Self {
        Self::Bool(v)
    }
}

impl From<&str> for Value {
    fn from(s: &str) -> Self {
        Self::Utf8String(s.to_string())
    }
}

impl From<String> for Value {
    fn from(s: String) -> Self {
        Self::Utf8String(s)
    }
}

impl TryInto<Value> for PathBuf {
    type Error = &'static str;

    fn try_into(self) -> Result<Value, Self::Error> {
        let s: ByteString = self.try_into()?;
        Ok(Value::ByteString(s))
    }
}

impl From<i64> for Value {
    fn from(v: i64) -> Self {
        Self::Integer(v)
    }
}

impl TryInto<Value> for usize {
    type Error = &'static str;

    fn try_into(self) -> Result<Value, Self::Error> {
        if self > i64::MAX as usize {
            Err("value is too large to represent as i64")
        } else {
            Ok(Value::Integer(self as i64))
        }
    }
}

impl<'de> Deserialize<'de> for Value {
    #[inline]
    fn deserialize<D>(deserializer: D) -> Result<Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct ValueVisitor;

        impl<'de> Visitor<'de> for ValueVisitor {
            type Value = Value;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("any valid BSER value")
            }

            #[inline]
            fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
                Ok(Value::Bool(value))
            }

            #[inline]
            fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
                Ok(Value::Integer(value))
            }

            /*
            #[inline]
            fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
                // maybe_put_int! doesn't work for u64 because it converts to i64
                // internally.
                if v > (i64::MAX as u64) {
                    Err(serde::de::Error::custom(format!(
                        "value {} is too large to represent as a BSER integer",
                        v
                    )))
                } else {
                    Ok(Value::Integer(v as i64))
                }
            }
            */

            #[inline]
            fn visit_f64<E>(self, value: f64) -> Result<Value, E> {
                Ok(Value::Real(value))
            }

            #[inline]
            fn visit_bytes<E>(self, value: &[u8]) -> Result<Self::Value, E> {
                Ok(Value::ByteString(value.to_vec().into()))
            }

            #[inline]
            fn visit_byte_buf<E>(self, value: Vec<u8>) -> Result<Self::Value, E> {
                Ok(Value::ByteString(value.into()))
            }

            #[inline]
            fn visit_str<E>(self, value: &str) -> Result<Value, E>
            where
                E: serde::de::Error,
            {
                self.visit_string(String::from(value))
            }

            #[inline]
            fn visit_string<E>(self, value: String) -> Result<Value, E> {
                Ok(Value::Utf8String(value))
            }

            #[inline]
            fn visit_some<D>(self, deserializer: D) -> Result<Value, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                Deserialize::deserialize(deserializer)
            }

            #[inline]
            fn visit_none<E>(self) -> Result<Value, E> {
                Ok(Value::Null)
            }

            #[inline]
            fn visit_unit<E>(self) -> Result<Value, E> {
                Ok(Value::Null)
            }

            #[inline]
            fn visit_seq<V>(self, mut visitor: V) -> Result<Value, V::Error>
            where
                V: SeqAccess<'de>,
            {
                let mut vec = Vec::new();

                while let Some(elem) = visitor.next_element()? {
                    vec.push(elem);
                }

                Ok(Value::Array(vec))
            }

            fn visit_map<V>(self, mut visitor: V) -> Result<Value, V::Error>
            where
                V: MapAccess<'de>,
            {
                match visitor.next_key()? {
                    Some(Value::ByteString(key)) => {
                        let mut values = HashMap::new();

                        values.insert(
                            key.try_into().map_err(serde::de::Error::custom)?,
                            visitor.next_value()?,
                        );
                        while let Some((key, value)) = visitor.next_entry()? {
                            values.insert(key, value);
                        }

                        Ok(Value::Object(values))
                    }
                    Some(Value::Utf8String(key)) => {
                        let mut values = HashMap::new();

                        values.insert(key, visitor.next_value()?);
                        while let Some((key, value)) = visitor.next_entry()? {
                            values.insert(key, value);
                        }

                        Ok(Value::Object(values))
                    }
                    Some(value) => Err(serde::de::Error::custom(format!(
                        "value {:?} is illegal as a key in a BSER map",
                        value
                    ))),
                    None => Ok(Value::Object(HashMap::new())),
                }
            }
        }

        deserializer.deserialize_any(ValueVisitor)
    }
}

impl Serialize for Value {
    #[inline]
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: ::serde::Serializer,
    {
        match *self {
            Value::Null => serializer.serialize_unit(),
            Value::Bool(b) => serializer.serialize_bool(b),
            Value::Integer(n) => serializer.serialize_i64(n),
            Value::Real(n) => serializer.serialize_f64(n),
            Value::Utf8String(ref s) => serializer.serialize_str(s),
            Value::ByteString(ref b) => serializer.serialize_bytes(b.as_bytes()),
            Value::Array(ref v) => v.serialize(serializer),
            Value::Object(ref m) => {
                use serde::ser::SerializeMap;
                let mut map = serializer.serialize_map(Some(m.len()))?;
                for (k, v) in m {
                    map.serialize_key(k)?;
                    map.serialize_value(v)?;
                }
                map.end()
            }
        }
    }
}
</file>

<file path="crates/serde_bser/Cargo.toml">
[package]
name = "serde_bser"
version = "0.4.0"
authors = ["Rain <rain1@fb.com>", "Wez Furlong"]
edition = "2021"
description = "Implements the Watchman BSER encoding for serde. https://facebook.github.io/watchman/docs/bser.html"
documentation = "https://docs.rs/serde_bser"
license = "MIT"

[dependencies]
anyhow = "1.0"
byteorder = "1.3"
bytes = { version = "1.9", features = ["serde"] }
serde = { version = "1.0.126", features = ["derive", "rc"] }
serde_bytes = "0.11"
thiserror = "2.0"

[dev-dependencies]
maplit = "1.0"

[features]
debug_bytes = []
default = []

[lints.rust]
unexpected_cfgs = { level = "warn", check-cfg = ["cfg(fbcode_build)"] }
</file>

<file path="crates/unison-fsmonitor/Cargo.toml">
[package]
name = "unison-fsmonitor"
version = "0.1.0"
edition = "2021"
description = "Unison V1 filesystem-monitor helper backed by Watchman or native notifications"
license = "MIT"
repository = "https://github.com/auron-labs/watchman-rs"
homepage = "https://github.com/auron-labs/watchman-rs"
keywords = ["unison", "watchman", "filesystem", "notify"]
categories = ["command-line-utilities", "filesystem"]

[[bin]]
name = "unison-fsmonitor"
path = "src/main.rs"

[dependencies]
notify = "8.2.0"
serde = { version = "1.0", features = ["derive"] }
thiserror = "2.0"
tokio = { version = "1.45", features = ["io-std", "io-util", "macros", "process", "rt-multi-thread", "sync", "time"] }
tracing = "0.1"
tracing-subscriber = { version = "0.3", features = ["env-filter"] }
watchman-client = { version = "0.1.0", path = "../watchman-client" }

[dev-dependencies]
tokio = { version = "1.45", features = ["io-std", "io-util", "macros", "process", "rt-multi-thread", "sync", "time"] }

[lints.rust]
unexpected_cfgs = { level = "warn", check-cfg = ["cfg(fbcode_build)"] }
</file>

<file path="crates/watchman/src/scm/git.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::path::Path;

use super::{command_output, command_output_bytes, output_lines, output_nul_paths};

pub fn merge_base(repo_root: &Path, mergebase_with: &str) -> Result<String, String> {
    command_output(repo_root, "git", &["merge-base", "HEAD", mergebase_with])
}

pub fn changed_files(repo_root: &Path, mergebase: &str) -> Result<Vec<String>, String> {
    output_nul_paths(command_output_bytes(
        repo_root,
        "git",
        &[
            "diff",
            "--name-only",
            "-z",
            "--diff-filter=ACMRTD",
            mergebase,
        ],
    )?)
    .into_iter()
    .map(Ok)
    .collect()
}

pub fn commits_prior_to_and_including(
    repo_root: &Path,
    commit: &str,
    max_commits: usize,
) -> Result<Vec<String>, String> {
    let count = max_commits.to_string();
    Ok(output_lines(command_output(
        repo_root,
        "git",
        &["rev-list", "--max-count", &count, commit],
    )?))
}
</file>

<file path="crates/watchman/src/cookie_sync.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::config::Configuration;
const DEFAULT_IGNORE_VCS: &[&str] = &[".git", ".svn", ".hg", ".jj"];

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct SyncResult {
    pub cookie_file_names: Vec<PathBuf>,
}

#[derive(Debug)]
pub struct CookieSync {
    root_path: PathBuf,
    cookie_prefix: String,
    serial: AtomicU32,
    pending: Mutex<HashMap<PathBuf, Arc<PendingCookie>>>,
}

#[derive(Debug)]
struct PendingCookie {
    remaining: AtomicUsize,
    state: Mutex<PendingState>,
    cv: Condvar,
}

#[derive(Debug, Default)]
struct PendingState {
    done: bool,
    aborted: bool,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum SyncWaitOutcome {
    Observed(SyncResult),
    Aborted,
}

impl CookieSync {
    pub fn new(root_path: impl Into<PathBuf>) -> Self {
        let hostname = get_hostname();
        let pid = std::process::id();
        Self {
            root_path: root_path.into(),
            cookie_prefix: format!(".watchman-cookie-{hostname}-{pid}-"),
            serial: AtomicU32::new(0),
            pending: Mutex::new(HashMap::new()),
        }
    }

    pub fn is_cookie_path(&self, path: &Path) -> bool {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(&self.cookie_prefix))
    }

    pub fn sync_to_now<F>(&self, timeout: Duration, mut drain: F) -> io::Result<SyncResult>
    where
        F: FnMut() -> io::Result<()>,
    {
        let deadline = Instant::now() + timeout;
        loop {
            let sync_result = self.sync()?;
            drain()?;
            let now = Instant::now();
            if now >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "syncToNow: timed out waiting for cookie file to be observed by watcher within {} milliseconds",
                        timeout.as_millis()
                    ),
                ));
            }
            let remaining = deadline.saturating_duration_since(now);
            match sync_result.wait(remaining) {
                Ok(SyncWaitOutcome::Observed(result)) => return Ok(result),
                Ok(SyncWaitOutcome::Aborted) => continue,
                Err(err) => return Err(err),
            }
        }
    }

    pub fn sync(&self) -> io::Result<PendingSync> {
        self.sync_impl(false)
    }

    pub fn notify_cookie(&self, path: &Path) {
        let cookie = {
            let mut pending = self.pending.lock().expect("cookie pending lock poisoned");
            pending.remove(path)
        };
        if let Some(cookie) = cookie {
            cookie.notify();
            let _ = fs::remove_file(path);
        }
    }

    pub fn abort_all_cookies(&self) {
        let cookies = {
            let mut pending = self.pending.lock().expect("cookie pending lock poisoned");
            std::mem::take(&mut *pending)
        };
        for cookie in cookies.values() {
            cookie.abort();
        }
    }

    fn sync_impl(&self, fallback_only_root: bool) -> io::Result<PendingSync> {
        let cookie_dirs = self.cookie_dirs(fallback_only_root)?;
        let serial = self.serial.fetch_add(1, Ordering::AcqRel);
        let pending_cookie = Arc::new(PendingCookie::new(cookie_dirs.len()));
        let mut cookie_file_names = Vec::with_capacity(cookie_dirs.len());

        let mut pending_map = self.pending.lock().expect("cookie pending lock poisoned");
        for dir in &cookie_dirs {
            let cookie_path = dir.join(format!("{}{}", self.cookie_prefix, serial));
            if let Err(err) = fs::File::create(&cookie_path) {
                let missing_preferred_dir = err.kind() == io::ErrorKind::NotFound
                    && dir != &self.root_path
                    && !fallback_only_root;
                if missing_preferred_dir {
                    for path in &cookie_file_names {
                        pending_map.remove(path);
                        let _ = fs::remove_file(path);
                    }
                    drop(pending_map);
                    return self.sync_impl(true);
                }
                return Err(io::Error::new(
                    err.kind(),
                    format!("sync: creat({}) failed: {err}", cookie_path.display()),
                ));
            }

            pending_map.insert(cookie_path.clone(), Arc::clone(&pending_cookie));
            cookie_file_names.push(cookie_path);
        }
        drop(pending_map);

        Ok(PendingSync {
            pending: pending_cookie,
            cookie_file_names,
        })
    }

    fn cookie_dirs(&self, fallback_only_root: bool) -> io::Result<Vec<PathBuf>> {
        if fallback_only_root {
            return validate_root_dir(&self.root_path).map(|_| vec![self.root_path.clone()]);
        }

        let ignore_vcs = read_ignore_vcs(&self.root_path)?;
        for vcs in ignore_vcs {
            let candidate = self.root_path.join(vcs);
            if candidate.is_dir() {
                return Ok(vec![candidate]);
            }
        }
        validate_root_dir(&self.root_path).map(|_| vec![self.root_path.clone()])
    }
}

#[derive(Debug)]
pub struct PendingSync {
    pending: Arc<PendingCookie>,
    cookie_file_names: Vec<PathBuf>,
}

impl PendingSync {
    pub fn wait(&self, timeout: Duration) -> io::Result<SyncWaitOutcome> {
        self.pending.wait(timeout).map(|done| {
            if done {
                SyncWaitOutcome::Observed(SyncResult {
                    cookie_file_names: self.cookie_file_names.clone(),
                })
            } else {
                SyncWaitOutcome::Aborted
            }
        })
    }

    pub fn cookie_file_names(&self) -> &[PathBuf] {
        &self.cookie_file_names
    }
}

impl PendingCookie {
    fn new(num_cookies: usize) -> Self {
        Self {
            remaining: AtomicUsize::new(num_cookies),
            state: Mutex::new(PendingState::default()),
            cv: Condvar::new(),
        }
    }

    fn wait(&self, timeout: Duration) -> io::Result<bool> {
        let state = self.state.lock().expect("pending state lock poisoned");
        let (state, _) = self
            .cv
            .wait_timeout_while(state, timeout, |state| !state.done && !state.aborted)
            .expect("pending state wait lock poisoned");
        if state.done {
            Ok(true)
        } else if state.aborted {
            Ok(false)
        } else {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "cookie wait timed out",
            ))
        }
    }

    fn notify(&self) {
        if self.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
            let mut state = self.state.lock().expect("pending state lock poisoned");
            state.done = true;
            self.cv.notify_all();
        }
    }

    fn abort(&self) {
        let mut state = self.state.lock().expect("pending state lock poisoned");
        state.aborted = true;
        self.cv.notify_all();
    }
}

fn validate_root_dir(root_path: &Path) -> io::Result<()> {
    if !root_path.exists() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("watch root {} is missing", root_path.display()),
        ));
    }
    if !root_path.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("watch root {} is not a directory", root_path.display()),
        ));
    }
    Ok(())
}

fn read_ignore_vcs(root_path: &Path) -> io::Result<Vec<String>> {
    let config = Configuration::for_root(root_path)?;
    let Some(ignore_vcs) = config.get_string_array("ignore_vcs")? else {
        return Ok(DEFAULT_IGNORE_VCS
            .iter()
            .map(|entry| entry.to_string())
            .collect());
    };
    Ok(ignore_vcs)
}

fn get_hostname() -> String {
    let mut buffer = [0_u8; 256];
    // SAFETY: libc::gethostname writes at most the provided buffer length.
    let status =
        unsafe { libc::gethostname(buffer.as_mut_ptr() as *mut libc::c_char, buffer.len()) };
    if status == 0 {
        let nul = buffer.iter().position(|b| *b == 0).unwrap_or(buffer.len());
        String::from_utf8_lossy(&buffer[..nul]).to_string()
    } else {
        "localhost".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_temp_root(label: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "watchman-cookie-sync-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    #[test]
    fn cookie_sync_prefers_first_existing_ignore_vcs_dir() {
        let root = unique_temp_root("preferred-dir");
        std::fs::create_dir_all(root.join(".hg")).unwrap();
        std::fs::write(root.join(".watchmanconfig"), "{}").unwrap();

        let sync = CookieSync::new(&root);
        let pending = sync.sync().unwrap();
        let cookie_path = pending.cookie_file_names().first().unwrap();
        assert!(cookie_path.starts_with(root.join(".hg")));

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn cookie_sync_retries_on_root_when_preferred_dir_disappears() {
        let root = unique_temp_root("dir-disappears");
        let preferred = root.join(".git");
        std::fs::create_dir_all(&preferred).unwrap();

        let sync = CookieSync::new(&root);
        std::fs::remove_dir_all(&preferred).unwrap();

        let pending = sync.sync().unwrap();
        let cookie_path = pending.cookie_file_names().first().unwrap();
        assert!(cookie_path.starts_with(&root));
        assert!(!cookie_path.starts_with(root.join(".git")));

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn cookie_sync_returns_error_when_root_is_missing() {
        let root = unique_temp_root("root-missing");
        std::fs::remove_dir_all(&root).unwrap();

        let sync = CookieSync::new(&root);
        let err = sync.sync().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn cookie_sync_sync_to_now_retries_after_abort_before_timeout() {
        let root = unique_temp_root("retry-abort");
        let sync = Arc::new(CookieSync::new(&root));
        let sync_for_drain = Arc::clone(&sync);
        let mut drained_once = false;

        let result = sync
            .sync_to_now(Duration::from_millis(500), move || {
                if !drained_once {
                    drained_once = true;
                    sync_for_drain.abort_all_cookies();
                    return Ok(());
                }

                let pending = sync_for_drain
                    .pending
                    .lock()
                    .expect("cookie pending lock poisoned")
                    .keys()
                    .next()
                    .cloned();
                if let Some(path) = pending {
                    sync_for_drain.notify_cookie(&path);
                }
                Ok(())
            })
            .unwrap();

        assert_eq!(result.cookie_file_names.len(), 1);
        let _ = std::fs::remove_dir_all(root);
    }
}
</file>

<file path="crates/watchman/src/signals.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::sync::atomic::{AtomicBool, Ordering};

static RELOAD_REQUESTED: AtomicBool = AtomicBool::new(false);
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

pub fn request_shutdown() {
    STOP_REQUESTED.store(true, Ordering::Relaxed);
}

pub fn request_reload() {
    RELOAD_REQUESTED.store(true, Ordering::Relaxed);
}

pub fn should_stop() -> bool {
    STOP_REQUESTED.load(Ordering::Relaxed)
}

pub fn should_reload() -> bool {
    RELOAD_REQUESTED.load(Ordering::Relaxed)
}

pub fn consume_reload_request() -> bool {
    RELOAD_REQUESTED.swap(false, Ordering::Relaxed)
}

#[cfg(unix)]
extern "C" fn termination_signal_handler(signal: libc::c_int) {
    if signal == libc::SIGTERM || signal == libc::SIGINT {
        request_shutdown();
    } else if signal == libc::SIGHUP {
        request_reload();
    }
}

#[cfg(unix)]
pub fn install_signal_handlers() {
    unsafe {
        libc::signal(
            libc::SIGTERM,
            termination_signal_handler as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            termination_signal_handler as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGHUP,
            termination_signal_handler as *const () as libc::sighandler_t,
        );
    }
}

#[cfg(not(unix))]
pub fn install_signal_handlers() {}

pub fn reset_stop_state_for_test() {
    STOP_REQUESTED.store(false, Ordering::Relaxed);
}

pub fn reset_reload_state_for_test() {
    RELOAD_REQUESTED.store(false, Ordering::Relaxed);
}

#[cfg(unix)]
pub fn handle_signal_for_test(signal: libc::c_int) {
    termination_signal_handler(signal);
}
</file>

<file path="crates/watchman/src/watcher_linux.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc;

use notify::event::{CreateKind, ModifyKind, RemoveKind, RenameMode};
use notify::{Config, RecommendedWatcher, RecursiveMode, Watcher};

use crate::watcher::{FileChange, FileChangeKind, WatcherBackendRuntime, WatcherOutcome};

pub fn start_linux_backend(root_path: &Path) -> io::Result<WatcherBackendRuntime> {
    let (tx, rx) = mpsc::channel();
    let mut watcher = RecommendedWatcher::new(
        move |result| {
            let _ = tx.send(result);
        },
        Config::default(),
    )
    .map_err(|err| io::Error::other(format!("failed to create inotify watcher: {err}")))?;

    watcher
        .watch(root_path, RecursiveMode::Recursive)
        .map_err(|err| io::Error::other(format!("failed to watch root with inotify: {err}")))?;

    Ok(WatcherBackendRuntime::new_inotify(watcher, rx))
}

pub fn translate_notify_event(
    root_path: &Path,
    event: notify::Event,
) -> io::Result<WatcherOutcome> {
    if event.need_rescan() {
        return Ok(WatcherOutcome::DesyncedRecrawl {
            reason: "IN_Q_OVERFLOW".to_string(),
        });
    }

    let mut changes = Vec::new();
    match event.kind {
        notify::EventKind::Create(CreateKind::Any | CreateKind::File | CreateKind::Folder) => {
            for path in event.paths {
                if let Some(path) = normalize_if_under_root(root_path, path) {
                    changes.push(FileChange {
                        path,
                        kind: FileChangeKind::Create,
                    });
                }
            }
        }
        notify::EventKind::Modify(ModifyKind::Name(mode)) => match mode {
            RenameMode::Both => {
                if let Some(from) = event
                    .paths
                    .first()
                    .cloned()
                    .and_then(|p| normalize_if_under_root(root_path, p))
                {
                    changes.push(FileChange {
                        path: from,
                        kind: FileChangeKind::Delete,
                    });
                }
                if let Some(to) = event
                    .paths
                    .get(1)
                    .cloned()
                    .and_then(|p| normalize_if_under_root(root_path, p))
                {
                    changes.push(FileChange {
                        path: to,
                        kind: FileChangeKind::Create,
                    });
                }
            }
            RenameMode::From => {
                if let Some(from) = event
                    .paths
                    .first()
                    .cloned()
                    .and_then(|p| normalize_if_under_root(root_path, p))
                {
                    changes.push(FileChange {
                        path: from,
                        kind: FileChangeKind::Delete,
                    });
                }
            }
            RenameMode::To => {
                if let Some(to) = event
                    .paths
                    .first()
                    .cloned()
                    .and_then(|p| normalize_if_under_root(root_path, p))
                {
                    changes.push(FileChange {
                        path: to,
                        kind: FileChangeKind::Create,
                    });
                }
            }
            _ => {}
        },
        notify::EventKind::Modify(_) => {
            for path in event.paths {
                if let Some(path) = normalize_if_under_root(root_path, path) {
                    changes.push(FileChange {
                        path,
                        kind: FileChangeKind::Modify,
                    });
                }
            }
        }
        notify::EventKind::Remove(RemoveKind::Any | RemoveKind::File | RemoveKind::Folder) => {
            for path in event.paths {
                if let Some(path) = normalize_if_under_root(root_path, path) {
                    changes.push(FileChange {
                        path,
                        kind: FileChangeKind::Delete,
                    });
                }
            }
        }
        _ => {}
    }

    Ok(WatcherOutcome::ApplyEvents(changes))
}

fn normalize_if_under_root(root_path: &Path, path: PathBuf) -> Option<PathBuf> {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::Normal(part) => normalized.push(part),
            Component::ParentDir => {
                if !normalized.pop() {
                    return None;
                }
            }
        }
    }
    normalized.starts_with(root_path).then_some(normalized)
}
</file>

<file path="crates/watchman-client/src/transport/unix.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::path::PathBuf;

use tokio::net::UnixStream;

use crate::Error;

/// Connect to a Watchman Unix domain socket.
pub(super) async fn connect(path: PathBuf) -> Result<UnixStream, Error> {
    UnixStream::connect(path)
        .await
        .map_err(Error::ConnectionError)
}
</file>

<file path="crates/watchman-client/src/expr.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Working with the watchman expression term syntax
use std::path::PathBuf;

use maplit::hashmap;
use serde::Serialize;
use serde_bser::value::Value;

use crate::pdu::*;

/// An expression term used to filter candidate files from query results.
#[derive(Serialize, Debug, Clone)]
#[serde(into = "Value")]
pub enum Expr {
    /// Always evaluates to true
    True,

    /// Always evaluates to false
    False,

    /// Inverts the match state of the child term
    Not(Box<Expr>),

    /// Evaluates to true IFF all child terms evaluate true
    All(Vec<Expr>),

    /// Evaluates to true if any child terms evaluate true
    Any(Vec<Expr>),

    /// Match on the parent directory structure
    /// <https://facebook.github.io/watchman/docs/expr/dirname.html>
    DirName(DirNameTerm),

    /// Case-insensitive match on the parent directory structure.
    /// <https://facebook.github.io/watchman/docs/expr/dirname.html>
    IDirName(DirNameTerm),

    /// Evaluates as true if the file exists, has size 0 and is a regular
    /// file or directory.
    /// <https://facebook.github.io/watchman/docs/expr/empty.html>
    Empty,

    /// Evaluates as true if the file exists; this is useful for filtering
    /// out notifications for files that have been deleted.
    /// Note that this term doesn't add value for `path` and `glob` generators
    /// which implicitly add this constraint.
    /// <https://facebook.github.io/watchman/docs/expr/exists.html>
    Exists,

    /// Performs a glob-style match against the file name
    /// <https://facebook.github.io/watchman/docs/expr/match.html>
    Match(MatchTerm),

    /// Performs a case-insensitive glob-style match against the file name.
    /// <https://facebook.github.io/watchman/docs/expr/match.html>
    IMatch(MatchTerm),

    /// Performs an exact match against the file name.
    /// <https://facebook.github.io/watchman/docs/expr/name.html>
    Name(NameTerm),

    /// Performs a case-insensitive exact match against the file name.
    /// <https://facebook.github.io/watchman/docs/expr/name.html>
    IName(NameTerm),

    /// Use PCRE to match the filename.
    /// Note that this is an optional server feature and using this term
    /// on a server that doesn't support this feature will generate an
    /// error in response to the query.
    /// <https://facebook.github.io/watchman/docs/expr/pcre.html>
    Pcre(PcreTerm),

    /// Use case-insensitive PCRE to match the filename.
    /// Note that this is an optional server feature and using this term
    /// on a server that doesn't support this feature will generate an
    /// error in response to the query.
    /// <https://facebook.github.io/watchman/docs/expr/pcre.html>
    IPcre(PcreTerm),

    /// Evaluates as true if the specified time property of the file is
    /// greater than the since value.
    /// <https://facebook.github.io/watchman/docs/expr/since.html>
    Since(SinceTerm),

    /// Evaluate as true if the size of a file matches the specified constraint.
    /// Files that do not presently exist will evaluate as false.
    /// <https://facebook.github.io/watchman/docs/expr/size.html>
    Size(RelOp),

    /// Evaluate as true if the filename suffix (also known as extension)
    /// matches the provided set of suffixes.
    /// Suffix matches are always case insensitive.
    /// `php` matches `foo.php` and `foo.PHP` but not `foophp`.
    /// <https://facebook.github.io/watchman/docs/expr/suffix.html>
    Suffix(Vec<PathBuf>),

    /// Evaluate as true if the file type exactly matches the specified type.
    FileType(FileType),
}

impl From<Expr> for Value {
    fn from(val: Expr) -> Self {
        match val {
            Expr::True => "true".into(),
            Expr::False => "false".into(),
            Expr::Not(expr) => Value::Array(vec!["not".into(), (*expr).into()]),
            Expr::All(expr) => {
                let mut expr: Vec<Value> = expr.into_iter().map(Into::into).collect();
                expr.insert(0, "allof".into());
                Value::Array(expr)
            }
            Expr::Any(expr) => {
                let mut expr: Vec<Value> = expr.into_iter().map(Into::into).collect();
                expr.insert(0, "anyof".into());
                Value::Array(expr)
            }
            Expr::DirName(term) => {
                let mut expr: Vec<Value> = vec!["dirname".into(), term.path.try_into().unwrap()];
                if let Some(depth) = term.depth {
                    expr.push(depth.into_term("depth"));
                }
                expr.into()
            }
            Expr::IDirName(term) => {
                let mut expr: Vec<Value> = vec!["idirname".into(), term.path.try_into().unwrap()];
                if let Some(depth) = term.depth {
                    expr.push(depth.into_term("depth"));
                }
                expr.into()
            }
            Expr::Empty => "empty".into(),
            Expr::Exists => "exists".into(),
            Expr::Match(term) => vec![
                "match".into(),
                term.glob.into(),
                if term.wholename {
                    "wholename"
                } else {
                    "basename"
                }
                .into(),
                Value::Object(hashmap! {
                    "includedotfiles".to_string() => term.include_dot_files.into(),
                    "noescape".to_string() => term.no_escape.into()
                }),
            ]
            .into(),
            Expr::IMatch(term) => vec![
                "imatch".into(),
                term.glob.into(),
                if term.wholename {
                    "wholename"
                } else {
                    "basename"
                }
                .into(),
                Value::Object(hashmap! {
                    "includedotfiles".to_string() => term.include_dot_files.into(),
                    "noescape".to_string() => term.no_escape.into()
                }),
            ]
            .into(),
            Expr::Name(term) => vec![
                "name".into(),
                Value::Array(
                    term.paths
                        .into_iter()
                        .map(|p| p.try_into().unwrap())
                        .collect(),
                ),
                if term.wholename {
                    "wholename"
                } else {
                    "basename"
                }
                .into(),
            ]
            .into(),
            Expr::IName(term) => vec![
                "iname".into(),
                Value::Array(
                    term.paths
                        .into_iter()
                        .map(|p| p.try_into().unwrap())
                        .collect(),
                ),
                if term.wholename {
                    "wholename"
                } else {
                    "basename"
                }
                .into(),
            ]
            .into(),
            Expr::Pcre(term) => vec![
                "pcre".into(),
                term.pattern.into(),
                if term.wholename {
                    "wholename"
                } else {
                    "basename"
                }
                .into(),
            ]
            .into(),
            Expr::IPcre(term) => vec![
                "ipcre".into(),
                term.pattern.into(),
                if term.wholename {
                    "wholename"
                } else {
                    "basename"
                }
                .into(),
            ]
            .into(),
            Expr::Since(term) => match term {
                SinceTerm::ObservedClock(c) => {
                    vec!["since".into(), c.into(), "oclock".into()].into()
                }
                SinceTerm::CreatedClock(c) => {
                    vec!["since".into(), c.into(), "cclock".into()].into()
                }
                SinceTerm::MTime(c) => {
                    vec!["since".into(), c.to_string().into(), "mtime".into()].into()
                }
                SinceTerm::CTime(c) => {
                    vec!["since".into(), c.to_string().into(), "ctime".into()].into()
                }
            },
            Expr::Size(term) => term.into_term("size"),
            Expr::Suffix(term) => vec![
                "suffix".into(),
                Value::Array(term.into_iter().map(|p| p.try_into().unwrap()).collect()),
            ]
            .into(),
            Expr::FileType(term) => vec!["type".into(), term.to_string().into()].into(),
        }
    }
}

/// Performs an exact match against the file name.
/// <https://facebook.github.io/watchman/docs/expr/name.html>
#[derive(Clone, Debug)]
pub struct NameTerm {
    pub paths: Vec<PathBuf>,
    /// By default, the name is evaluated against the basename portion
    /// of the filename.  Set wholename=true to have it match against
    /// the path relative to the root of the project.
    pub wholename: bool,
}

/// Match on the parent directory structure
/// <https://facebook.github.io/watchman/docs/expr/dirname.html>
#[derive(Clone, Debug)]
pub struct DirNameTerm {
    /// The path to a directory
    pub path: PathBuf,
    /// Specifies the matching depth.  A file has depth == 0
    /// if it is contained directory within `path`, depth == 1 if
    /// it is in a direct child directory of `path`, depth == 2 if
    /// in a grand-child directory and so on.
    /// If None, the default is considered to GreaterOrEqual depth 0.
    pub depth: Option<RelOp>,
}

/// Use PCRE to match the filename.
/// Note that this is an optional server feature and using this term
/// on a server that doesn't support this feature will generate an
/// error in response to the query.
/// <https://facebook.github.io/watchman/docs/expr/pcre.html>
#[derive(Clone, Debug, Default)]
pub struct PcreTerm {
    /// The perl compatible regular expression
    pub pattern: String,

    /// By default, the name is evaluated against the basename portion
    /// of the filename.  Set wholename=true to have it match against
    /// the path relative to the root of the project.
    pub wholename: bool,
}

/// Encodes the match expression term
/// <https://facebook.github.io/watchman/docs/expr/match.html>
#[derive(Clone, Debug, Default)]
pub struct MatchTerm {
    /// The glob expression to evaluate
    pub glob: String,
    /// By default, the glob is evaluated against the basename portion
    /// of the filename.  Set wholename=true to have it match against
    /// the path relative to the root of the project.
    pub wholename: bool,
    /// By default, paths whose names start with a `.` are not matched.
    /// Set include_dot_files=true to include them
    pub include_dot_files: bool,
    /// By default, backslashes in the pattern escape the next character.
    /// To have `\` treated literally, set no_escape=true.
    pub no_escape: bool,
}

/// Specifies a relational comparison with an integer value
#[derive(Clone, Debug)]
pub enum RelOp {
    Equal(usize),
    NotEqual(usize),
    Greater(usize),
    GreaterOrEqual(usize),
    Less(usize),
    LessOrEqual(usize),
}

impl RelOp {
    fn into_term(self, field: &str) -> Value {
        let (op, value) = match self {
            Self::Equal(value) => ("eq", value),
            Self::NotEqual(value) => ("ne", value),
            Self::Greater(value) => ("gt", value),
            Self::GreaterOrEqual(value) => ("ge", value),
            Self::Less(value) => ("lt", value),
            Self::LessOrEqual(value) => ("le", value),
        };
        Value::Array(vec![field.into(), op.into(), value.try_into().unwrap()])
    }
}

/// Evaluates as true if the specified time property of the file is greater
/// than the since value.
/// <https://facebook.github.io/watchman/docs/expr/since.html>
#[derive(Clone, Debug)]
pub enum SinceTerm {
    /// Yield true if the file was observed to be modified more recently than
    /// the specified clockspec
    ObservedClock(ClockSpec),

    /// Yield true if the file changed from !exists -> exists more recently
    /// than the specified clockspec
    CreatedClock(ClockSpec),

    /// Yield true if the mtime stat field is >= the provided timestamp.
    /// Note that this is >= because it has 1-second granularity.
    MTime(i64),

    /// Yield true if the ctime stat field is >= the provided timestamp.
    /// Note that this is >= because it has 1-second granularity.
    CTime(i64),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn val(expr: Expr) -> Value {
        expr.into()
    }

    #[test]
    fn exprs() {
        assert_eq!(val(Expr::True), "true".into());
        assert_eq!(val(Expr::False), "false".into());
        assert_eq!(val(Expr::Empty), "empty".into());
        assert_eq!(val(Expr::Exists), "exists".into());
        assert_eq!(
            val(Expr::Not(Box::new(Expr::False))),
            vec!["not".into(), "false".into()].into()
        );
        assert_eq!(
            val(Expr::All(vec![Expr::True, Expr::False])),
            vec!["allof".into(), "true".into(), "false".into()].into()
        );
        assert_eq!(
            val(Expr::Any(vec![Expr::True, Expr::False])),
            vec!["anyof".into(), "true".into(), "false".into()].into()
        );

        assert_eq!(
            val(Expr::DirName(DirNameTerm {
                path: "foo".into(),
                depth: None,
            })),
            vec!["dirname".into(), Value::ByteString("foo".into())].into()
        );
        assert_eq!(
            val(Expr::IDirName(DirNameTerm {
                path: "foo".into(),
                depth: None,
            })),
            vec!["idirname".into(), Value::ByteString("foo".into())].into()
        );
        assert_eq!(
            val(Expr::DirName(DirNameTerm {
                path: "foo".into(),
                depth: Some(RelOp::GreaterOrEqual(1)),
            })),
            vec![
                "dirname".into(),
                Value::ByteString("foo".into()),
                vec!["depth".into(), "ge".into(), 1.into()].into()
            ]
            .into()
        );
        assert_eq!(
            val(Expr::IDirName(DirNameTerm {
                path: "foo".into(),
                depth: Some(RelOp::GreaterOrEqual(1)),
            })),
            vec![
                "idirname".into(),
                Value::ByteString("foo".into()),
                vec!["depth".into(), "ge".into(), 1.into()].into()
            ]
            .into()
        );

        assert_eq!(
            val(Expr::Match(MatchTerm {
                glob: "*.txt".into(),
                ..Default::default()
            })),
            vec![
                "match".into(),
                "*.txt".into(),
                "basename".into(),
                hashmap! {
                    "includedotfiles".to_string() => Value::Bool(false),
                    "noescape".to_string() => Value::Bool(false),
                }
                .into()
            ]
            .into()
        );
        assert_eq!(
            val(Expr::IMatch(MatchTerm {
                glob: "*.txt".into(),
                ..Default::default()
            })),
            vec![
                "imatch".into(),
                "*.txt".into(),
                "basename".into(),
                hashmap! {
                    "includedotfiles".to_string() => Value::Bool(false),
                    "noescape".to_string() => Value::Bool(false),
                }
                .into()
            ]
            .into()
        );

        assert_eq!(
            val(Expr::Match(MatchTerm {
                glob: "*.txt".into(),
                wholename: true,
                include_dot_files: true,
                ..Default::default()
            })),
            vec![
                "match".into(),
                "*.txt".into(),
                "wholename".into(),
                hashmap! {
                    "includedotfiles".to_string() => Value::Bool(true),
                    "noescape".to_string() => Value::Bool(false),
                }
                .into()
            ]
            .into()
        );
        assert_eq!(
            val(Expr::IMatch(MatchTerm {
                glob: "*.txt".into(),
                wholename: true,
                include_dot_files: true,
                no_escape: true,
            })),
            vec![
                "imatch".into(),
                "*.txt".into(),
                "wholename".into(),
                hashmap! {
                    "includedotfiles".to_string() => Value::Bool(true),
                    "noescape".to_string() => Value::Bool(true),
                }
                .into()
            ]
            .into()
        );

        assert_eq!(
            val(Expr::Name(NameTerm {
                paths: vec!["foo".into()],
                wholename: true,
            })),
            vec![
                "name".into(),
                vec![Value::ByteString("foo".into())].into(),
                "wholename".into()
            ]
            .into()
        );
        assert_eq!(
            val(Expr::IName(NameTerm {
                paths: vec!["foo".into()],
                wholename: true,
            })),
            vec![
                "iname".into(),
                vec![Value::ByteString("foo".into())].into(),
                "wholename".into()
            ]
            .into()
        );
        assert_eq!(
            val(Expr::IName(NameTerm {
                paths: vec!["foo".into()],
                wholename: false,
            })),
            vec![
                "iname".into(),
                vec![Value::ByteString("foo".into())].into(),
                "basename".into()
            ]
            .into()
        );

        assert_eq!(
            val(Expr::Pcre(PcreTerm {
                pattern: "foo$".into(),
                wholename: true,
            })),
            vec!["pcre".into(), "foo$".into(), "wholename".into()].into()
        );
        assert_eq!(
            val(Expr::IPcre(PcreTerm {
                pattern: "foo$".into(),
                wholename: false,
            })),
            vec!["ipcre".into(), "foo$".into(), "basename".into()].into()
        );
        assert_eq!(
            val(Expr::IPcre(PcreTerm {
                pattern: "foo$".into(),
                wholename: true,
            })),
            vec!["ipcre".into(), "foo$".into(), "wholename".into()].into()
        );

        assert_eq!(
            val(Expr::FileType(FileType::Regular)),
            vec!["type".into(), "f".into()].into()
        );

        assert_eq!(
            val(Expr::Suffix(vec!["php".into(), "js".into()])),
            vec![
                "suffix".into(),
                vec![
                    Value::ByteString("php".into()),
                    Value::ByteString("js".into())
                ]
                .into()
            ]
            .into()
        );

        assert_eq!(
            val(Expr::Since(SinceTerm::ObservedClock(ClockSpec::null()))),
            vec!["since".into(), "c:0:0".into(), "oclock".into()].into()
        );
    }
}
</file>

<file path="crates/watchman-client/src/fields.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Defines the fields used in the query result structs

// don't show deprecation warnings about NewField when we build this file
#![allow(deprecated)]

use std::path::PathBuf;

use serde::Deserialize;
use serde_bser::bytestring::ByteString;

use crate::prelude::*;

/// This trait is used to furnish the caller with the watchman
/// field name for an entry in the file results
#[doc(hidden)]
pub trait QueryFieldName {
    fn field_name() -> &'static str;
}

/// This trait is used to produce the complete list of file
/// result field names for a query
#[doc(hidden)]
pub trait QueryFieldList {
    fn field_list() -> Vec<&'static str>;
}

/// This macro defines a field struct that can be composed using
/// the `query_result_type!` macro into a struct that can be used
/// with the `Client::query` method.
macro_rules! define_field {(
    $(#[$meta:meta])*
    $tyname:ident, $ty:ty, $field_name:literal) => {
        #[derive(Deserialize, Clone, Debug)]
        $(#[$meta])*
        pub struct $tyname {
            #[serde(rename = $field_name)]
            val: $ty,
        }

        impl QueryFieldName for $tyname {
            fn field_name() -> &'static str {
                $field_name
            }
        }

        impl $tyname {
            /// Fields should only be consumed when constructed via a QueryResult.
            /// This constructor is provided for users to easily mock out
            /// QueryResult objects in tests.
            pub fn new(val: $ty) -> Self {
                $tyname { val }
            }

            /// Consumes the field and returns the underlying
            /// value storage
            pub fn into_inner(self) -> $ty {
                self.val
            }
        }

        impl std::ops::Deref for $tyname {
            type Target = $ty;
            fn deref(&self) -> &Self::Target {
                &self.val
            }
        }

        impl std::ops::DerefMut for $tyname {
            fn deref_mut(&mut self) -> &mut Self::Target {
                &mut self.val
            }
        }
    };
}

define_field!(
    /// The field corresponding to the `name` of the file.
    NameField,
    PathBuf,
    "name"
);

define_field!(
    /// Like NameField but does not assume UTF-8.
    BytesNameField,
    ByteString,
    "name"
);

define_field!(
    /// The field corresponding to the `exists` status of the file
    ExistsField,
    bool,
    "exists"
);

define_field!(
    /// The field corresponding to the `cclock` field.
    /// the cclock is the created clock; the clock value when we first observed the file,
    /// or the clock value when it last switched from !exists to exists.
    CreatedClockField,
    ClockSpec,
    "cclock"
);

define_field!(
    /// The field corresponding to the `oclock` field.
    /// the oclock is the observed clock; the clock value where we last observed some
    /// change in this file or its metadata.
    ObservedClockField,
    ClockSpec,
    "oclock"
);

define_field!(
    /// The field corresponding to the `content.sha1hex` field.
    /// For regular files this evaluates to the sha1 hash of the
    /// file contents.
    ContentSha1HexField,
    ContentSha1Hex,
    "content.sha1hex"
);

define_field!(
    /// The field corresponding to the `ctime` field.
    /// ctime is the last inode change time measured in integer seconds since the
    /// unix epoch.
    CTimeField,
    i64,
    "ctime"
);

define_field!(
    /// The field corresponding to the `ctime_f` field.
    /// ctime is the last inode change time measured in floating point seconds
    /// (including the fractional portion) since the unix epoch.
    CTimeAsFloatField,
    f32,
    "ctime_f"
);

define_field!(
    /// The field corresponding to the `ctime_ms` field.
    /// ctime is the last inode change time measured in integer milliseconds
    /// since the unix epoch.
    CTimeInMillisecondsField,
    i64,
    "ctime_ms"
);

define_field!(
    /// The field corresponding to the `ctime_us` field.
    /// ctime is the last inode change time measured in integer microseconds
    /// since the unix epoch.
    CTimeInMicrosecondsField,
    i64,
    "ctime_us"
);

define_field!(
    /// The field corresponding to the `ctime_ns` field.
    /// ctime is the last inode change time measured in integer nanoseconds
    /// since the unix epoch.
    CTimeInNanosecondsField,
    i64,
    "ctime_ns"
);

define_field!(
    /// The field corresponding to the `mtime` field.
    /// mtime is the last modified time measured in integer seconds
    /// since the unix epoch.
    MTimeField,
    i64,
    "mtime"
);

define_field!(
    /// The field corresponding to the `mtime_f` field.
    /// mtime is the last modified time measured in floating point seconds
    /// (including the fractional portion) since the unix epoch.
    MTimeAsFloatField,
    f32,
    "mtime_f"
);

define_field!(
    /// The field corresponding to the `mtime_ms` field.
    /// mtime is the last modified time measured in integer milliseconds
    /// since the unix epoch.
    MTimeInMillisecondsField,
    i64,
    "mtime_ms"
);

define_field!(
    /// The field corresponding to the `mtime_us` field.
    /// mtime is the last modified time measured in integer microseconds
    /// since the unix epoch.
    MTimeInMicrosecondsField,
    i64,
    "mtime_us"
);

define_field!(
    /// The field corresponding to the `mtime_ns` field.
    /// mtime is the last modified time measured in integer nanoseconds
    /// since the unix epoch.
    MTimeInNanosecondsField,
    i64,
    "mtime_ns"
);

define_field!(
    /// The field corresponding to the `atime` field.
    /// atime is the last access time measured in integer seconds
    /// since the unix epoch.
    ATimeField,
    i64,
    "atime"
);

define_field!(
    /// The field corresponding to the `atime_ms` field.
    /// atime is the last access time measured in integer milliseconds
    /// since the unix epoch.
    ATimeInMillisecondsField,
    i64,
    "atime_ms"
);

define_field!(
    /// The field corresponding to the `atime_us` field.
    /// atime is the last access time measured in integer microseconds
    /// since the unix epoch.
    ATimeInMicrosecondsField,
    i64,
    "atime_us"
);

define_field!(
    /// The field corresponding to the `atime_ns` field.
    /// atime is the last access time measured in integer nanoseconds
    /// since the unix epoch.
    ATimeInNanosecondsField,
    i64,
    "atime_ns"
);

define_field!(
    /// The field corresponding to the `size` field.
    /// This represents the size of the file in bytes.
    SizeField,
    u64,
    "size"
);

define_field!(
    /// The field corresponding to the `mode` field.
    /// This encodes the full file type and permission bits.
    /// Note that most programs and users are more comfortable with
    /// this value when printed in octal.
    /// It is recommended to use `FileTypeField` if all you need is the
    /// file type and not the permission bits, as it is cheaper to
    /// determine just the type in a virtualized filesystem.
    ModeAndPermissionsField,
    u64,
    "mode"
);

define_field!(
    /// The field corresponding to the `uid` field.
    /// The uid field is the owning uid expressed as an integer.
    /// This field is not meaningful on Windows.
    OwnerUidField,
    u32,
    "uid"
);

define_field!(
    /// The field corresponding to the `gid` field.
    /// The gid field is the owning gid expressed as an integer.
    /// This field is not meaningful on Windows.
    OwnerGidField,
    u32,
    "gid"
);

define_field!(
    /// The field corresponding to the `ino` field.
    /// The ino field is the inode number expressed as an integer.
    /// This field is not meaningful on Windows.
    InodeNumberField,
    u64,
    "ino"
);

define_field!(
    /// The field corresponding to the `dev` field.
    /// The dev field is the device number expressed as an integer.
    /// This field is not meaningful on Windows.
    DeviceNumberField,
    u64,
    "dev"
);

define_field!(
    /// The field corresponding to the `nlink` field.
    /// The nlink field is the number of hard links to the file
    /// expressed as an integer.
    NumberOfLinksField,
    u64,
    "nlink"
);

define_field!(
    /// The field corresponding to the `type` field.
    /// The type field encodes the type of the file.
    FileTypeField,
    FileType,
    "type"
);

define_field!(
    /// The field corresponding to the `symlink_target` field.
    /// For files of type symlink this evaluates to the result
    /// of readlink(2) on the file.
    SymlinkTargetField,
    Option<String>,
    "symlink_target"
);

define_field!(
    /// The field corresponding to the `new` field.
    /// The new field evaluates to true if a file is newer than
    /// the since generator criteria.
    ///
    /// Use of this field is discouraged as there are a number of
    /// situations in which the newness has a counter-intuitive
    /// value.  In addition, computing newness in a virtualized
    /// filesystem is relatively expensive.
    ///
    /// If your application needs to reason about the transition
    /// from `!exists -> exists` then you should track the
    /// `ExistsField` in your application.
    #[deprecated(note = "NewField can have counter-intuitive \
                         values in a number of situations so it \
                         is recommended that you track \
                         ExistsField instead")]
    NewField,
    bool,
    "new"
);

/// A macro to help define a type to hold file information from
/// a query.
/// This macro enables a type-safe way to define the set of fields
/// to be returned and de-serialize only those fields.
///
/// This defines a struct that will receive the name and content
/// hash fields from the results.  When used together with
/// `Client::query`, the query will automatically use the appropriate
/// list of field names:
///
/// ```
/// use serde::Deserialize;
/// use watchman_client::prelude::*;
///
/// query_result_type! {
///     struct NameAndHash {
///         name: NameField,
///         hash: ContentSha1HexField,
///     }
/// }
/// ```
///
/// The struct must consist of 2 or more fields; the macro subsystem
/// won't allow for generating an appropriate type definition for a single
/// field result.
///
/// If you need only a single field, look at [NameOnly](struct.NameOnly.html).
///
/// The field types must implement an undocumented trait that enables
/// the automatic field naming and correct deserialization regardless
/// of the field name in the struct.  As such, you should consider
/// the set of fields to be limited to those provided by this crate.
#[macro_export]
macro_rules! query_result_type {(
    $struct_vis:vis struct $tyname:ident {
        $($field_vis:vis $field_name:ident : $field_ty:ty),+ $(,)?
    }
    ) => (

#[derive(Deserialize, Debug, Clone)]
$struct_vis struct $tyname {
    $(
        #[serde(flatten)]
        $field_vis $field_name: $field_ty,
    )*
}

impl QueryFieldList for $tyname {
    fn field_list() -> Vec <&'static str> {
         vec![
        $(
            <$field_ty>::field_name(),
        )*
        ]
    }
}
    )
}

/// Use the `NameOnly` struct when your desired field list in your
/// query results consist only of the name field.
/// It is not possible to use the `query_result_type!` macro to define
/// an appropriate type due to limitations in the Rust macro system.
#[derive(Deserialize, Debug, Clone)]
#[serde(from = "PathBuf")]
pub struct NameOnly {
    pub name: NameField,
}

impl QueryFieldList for NameOnly {
    fn field_list() -> Vec<&'static str> {
        vec!["name"]
    }
}

impl From<PathBuf> for NameOnly {
    fn from(path: PathBuf) -> Self {
        Self {
            name: NameField { val: path },
        }
    }
}

#[derive(Deserialize, Debug, Clone)]
pub struct NoField {}

impl QueryFieldList for NoField {
    fn field_list() -> Vec<&'static str> {
        vec![]
    }
}

#[cfg(test)]
mod tests {
    #![allow(dead_code)]

    use super::*;

    query_result_type! {
        struct TimestampFields {
            atime: ATimeField,
            atime_ms: ATimeInMillisecondsField,
            atime_us: ATimeInMicrosecondsField,
            atime_ns: ATimeInNanosecondsField,
            mtime_ms: MTimeInMillisecondsField,
            mtime_us: MTimeInMicrosecondsField,
            mtime_ns: MTimeInNanosecondsField,
            ctime_ms: CTimeInMillisecondsField,
            ctime_us: CTimeInMicrosecondsField,
            ctime_ns: CTimeInNanosecondsField,
        }
    }

    #[test]
    fn timestamp_field_names_match_watchman_protocol() {
        assert_eq!(ATimeField::field_name(), "atime");
        assert_eq!(ATimeInMillisecondsField::field_name(), "atime_ms");
        assert_eq!(ATimeInMicrosecondsField::field_name(), "atime_us");
        assert_eq!(ATimeInNanosecondsField::field_name(), "atime_ns");
        assert_eq!(MTimeInMillisecondsField::field_name(), "mtime_ms");
        assert_eq!(MTimeInMicrosecondsField::field_name(), "mtime_us");
        assert_eq!(MTimeInNanosecondsField::field_name(), "mtime_ns");
        assert_eq!(CTimeInMillisecondsField::field_name(), "ctime_ms");
        assert_eq!(CTimeInMicrosecondsField::field_name(), "ctime_us");
        assert_eq!(CTimeInNanosecondsField::field_name(), "ctime_ns");
    }

    #[test]
    fn query_result_type_uses_field_names_for_timestamp_fields() {
        assert_eq!(
            TimestampFields::field_list(),
            vec![
                "atime", "atime_ms", "atime_us", "atime_ns", "mtime_ms", "mtime_us", "mtime_ns",
                "ctime_ms", "ctime_us", "ctime_ns",
            ]
        );
    }
}
</file>

<file path="PLAN.md">
# Implementation plan: `watchman-client` and `unison-fsmonitor`

## Metadata and outcome

- Status: proposed; implementation not started
- Prepared: 2026-08-07
- Baseline commit: `5591467`
- Feasibility: feasible, with moderate implementation and integration risk
- Outcome: `unison -repeat watch` works with binaries built, tested, packaged, and installed from this workspace
- Primary release platforms: Linux x86_64, macOS x86_64, and macOS arm64
- Additional build/test platform: Windows x86_64; do not publish a Windows artifact until its complete named-pipe path passes end-to-end tests

Implement two crates in order:

1. `watchman-client`, a library-only extraction of the current client API and transports.
2. `unison-fsmonitor`, a library plus an executable of the same name, using Watchman subscriptions by preference and recursive native notifications as a startup fallback.

The helper remains a separate process because Unison discovers it by executable name and controls it over stdin/stdout. “Built into this project” therefore means one workspace, dependency graph, CI system, release process, and installation package—not one daemon executable.

The dependency graph must stay acyclic:

```text
serde_bser
    |
    v
watchman-client
    |             \
    v              v
watchman        unison-fsmonitor
                    |
                    v
              native notify backend
```

`watchman-client` must never depend on `watchman`. The daemon and helper may both depend on `watchman-client`. The daemon crate temporarily re-exports the client API so existing Rust callers have a migration window.

## Current status

### Existing capabilities

- `crates/serde_bser` supplies the serialization format used on the daemon connection.
- `crates/watchman/src/client.rs` already implements discovery, requests, typed queries, clocks, root resolution, subscriptions, and unsubscription.
- `crates/watchman/src/expr.rs`, `fields.rs`, and `pdu.rs` already define the typed client surface.
- The daemon already supplies socket discovery, project-root resolution, clocks, subscriptions, unilateral notifications, and unsubscription.
- Focused watcher and subscription paths are implemented and tested.
- Unix socket transport exists. Windows named-pipe server/client primitives exist, although the public client currently rejects Windows.
- CI already builds and tests Linux and macOS. Release packaging already produces the daemon for Linux and macOS.

### Blocking gaps

| Area | Current state | Required state |
| --- | --- | --- |
| Client boundary | Client code is inside the daemon crate | Independent client crate with no daemon dependency |
| Helper | No helper package or executable | Installable `unison-fsmonitor` V1 helper |
| Backend selection | No helper backend abstraction | Watchman first, native fallback before any watch starts |
| Protocol safety | No helper state machine | Race-free acknowledgements, checked writes, strict stdout |
| Watch lifetime | No replica/link ownership model | Opaque handles, logical owners, physical refcounts, exact `RESET` |
| Integration proof | No end-to-end watch-mode test | Direct protocol, daemon/helper, native, and real-Unison tests |
| Packaging | Only `watchman` is shipped | Both executables in archives and package installation |
| Platform claims | Windows documentation and code disagree | Explicit daemon/client/helper/artifact support matrix |
| Baseline health | Full stable gates are not currently green | Clean baseline before extraction |

### Baseline defects to fix first

- `cargo fmt --check` reports formatting differences and stable-toolchain warnings from unstable `rustfmt.toml` options.
- `cargo clippy --workspace --all-targets -- -D warnings` reports existing failures.
- `cargo test --workspace` can select an ambient `/tmp/.git` as a root marker, so one test resolves `/tmp` instead of its fixture. Each root-discovery fixture must create its own local marker.

Do not weaken quality gates to hide these defects.

## Scope and non-goals

In scope:

- Extract and harden the client API.
- Preserve the old client import path through temporary re-exports.
- Support Unix sockets and Windows named pipes in the client.
- Implement the Unison filesystem-monitor V1 protocol.
- Support multiple replicas in one helper.
- Handle directory, file, missing-path, and followed-link watches.
- Prefer Watchman and fall back to recursive native notifications only before an active watch exists.
- Add bounded Watchman recovery with conservative rescans.
- Add full tests, CI, release packaging, installation, and documentation.

Out of scope:

- Changes to Unison.
- Embedding the helper protocol into the daemon process.
- A second daemon protocol.
- Guaranteeing zero duplicate notifications.
- Guaranteeing the narrowest possible changed path; safe ancestor reports are allowed.
- Silent runtime switching between backends after watches exist.
- Removing compatibility re-exports in the same release.
- Publishing Windows artifacts before Windows end-to-end acceptance is green.

## Correctness invariants

1. False positives are allowed; false negatives are not.
2. Monitoring is active before `OK` for `START`, `DIR`, or `LINK`.
3. A path stays pending until a `CHANGES` drain atomically takes ownership of it.
4. Events arriving during response output enter the next pending set.
5. `WAIT` registration and pending-state inspection are atomic.
6. Every non-`WAIT` input clears the wait set before processing.
7. An active backend is never silently replaced.
8. Overflow, recrawl, fresh instance, or uncertain recovery queues a whole-replica rescan.
9. Physical watches have explicit logical owners and outlive every owner except the last.
10. `RESET` is idempotent and produces no response.
11. Protocol stdout contains no logs or incidental text.
12. Every protocol write is checked and flushed at a defined boundary.
13. Library code returns errors instead of printing them.
14. Tests own their environment, roots, endpoints, runtime files, and child cleanup.

## Target layout

```text
Cargo.toml
crates/
  serde_bser/
  watchman-client/
    Cargo.toml
    src/
      lib.rs
      client.rs
      endpoint.rs
      expr.rs
      fields.rs
      pdu.rs
      transport/
        mod.rs
        unix.rs
        windows.rs
    examples/
      glob.rs
      since.rs
      state.rs
      subscribe.rs
      trigger.rs
    tests/
      discovery.rs
      framing.rs
      public_api.rs
      subscriptions.rs
  watchman/
    Cargo.toml
    src/
      lib.rs
      named_pipe.rs
      protocol.rs
      session.rs
      state.rs
      subscription.rs
      watcher.rs
  unison-fsmonitor/
    Cargo.toml
    src/
      lib.rs
      main.rs
      backend.rs
      config.rs
      monitor.rs
      notify_backend.rs
      path_codec.rs
      protocol.rs
      registry.rs
      watchman_backend.rs
    tests/
      protocol_process.rs
      notify_e2e.rs
      watchman_e2e.rs
      unison_e2e.rs
```

Files may be consolidated when a module would only forward a type, but responsibilities must not be merged back across crate boundaries.

## Design: `watchman-client`

### Package contract

- Package name: `watchman-client`.
- Import name: `watchman_client`.
- Type: library only.
- Initial version: `0.1.0`.
- Depends on local `serde_bser` and never on `watchman`.
- Documentation describes client behavior only.

Move these responsibilities from `crates/watchman`:

- Connector, client task, request queue, generic requests, roots, subscriptions, clocks, and client errors.
- Query expressions, query fields, query-result macro, and typed client PDU types.
- BSER framing/splitting and decoding tests.
- Windows named-pipe client code.
- Current client examples.

Keep daemon lifecycle, listeners, named-pipe server, root management, query execution, watchers, subscriptions, triggers, diagnostics, persistence, and state in `watchman`. Import shared typed PDU definitions from `watchman-client`; do not duplicate them.

### Public API

Preserve these names:

- `CanonicalPath`, `Client`, `ConnectionLost`, `Connector`, `Error`, and `ResolvedRoot`
- `Subscription`, `SubscriptionData`, and `Value`
- `expr`, `fields`, `pdu`, and `prelude`
- `query_result_type!`

Add a platform-neutral endpoint:

```rust
pub enum Endpoint {
    #[cfg(unix)]
    UnixSocket(PathBuf),
    #[cfg(windows)]
    NamedPipe(PathBuf),
}
```

`Connector` exposes:

- `new()`
- `watchman_cli_path(path)`
- `endpoint(endpoint)`
- `unix_domain_socket(path)` on Unix
- `named_pipe_path(path)` on Windows
- `resolve_endpoint()`
- `connect()`

Keep `resolve_unix_domain_path()` on Unix for one compatibility release, deprecate it in favor of `resolve_endpoint()`, and migrate workspace callers.

### Discovery and transport

Discovery order:

1. Explicit `Connector` endpoint.
2. `WATCHMAN_SOCK` interpreted as the current platform's endpoint.
3. Explicit discovery executable.
4. `watchman` through `PATH`.

Interpret the discovered socket-name as a Unix socket on Unix and a named pipe on Windows. Preserve discovery exit status and stderr in typed errors. Never accept diagnostic stdout as protocol data.

For the helper, use `UNISON_FSMONITOR_WATCHMAN` when set, then a sibling `watchman` executable, then `PATH`. This lets a combined archive work without changing general client discovery.

Create a private `ReadWriteStream` abstraction over `AsyncRead + AsyncWrite + Unpin + Send`. Put Unix connection code in `transport/unix.rs` and named-pipe client code in `transport/windows.rs`. Leave only named-pipe server responsibilities in the daemon.

### Reliability work

Include this work during extraction:

- Remove direct stderr output from the client background task.
- Deliver terminal failures to all queued requests and active subscriptions.
- Remove subscription routing state when a subscribe request fails.
- Make cancellation tolerate an already-canceled subscription.
- Prove unilateral messages do not consume normal request responses.
- Bound maximum frame size.
- Preserve FIFO request ordering.
- Avoid debug output that exposes raw protocol payloads or environment values.
- Correct error text while retaining compatible public variants where possible.

### Compatibility

`crates/watchman/src/lib.rs` re-exports all primary client types, modules, prelude contents, and the macro from `watchman_client`. New code is documented against `watchman-client`. Do not deprecate the old path until the first release containing both paths; removal is a later semver decision.

### Required client tests

- Every discovery precedence branch.
- Both supported socket-name response fields.
- Non-zero discovery status with preserved stderr.
- Frame splits at every byte boundary, multiple frames per read, malformed frames, and oversized frames.
- FIFO response routing with interleaved unilateral notifications.
- Failed subscribe cleanup, cancellation, and connection-loss delivery.
- Unix socket process connection.
- Windows named-pipe process connection.
- Compile fixtures for both old and new import paths.
- Doctests and all moved examples.

## Design: `unison-fsmonitor`

### Package contract and configuration

- Package and binary name: `unison-fsmonitor`.
- Library target: `unison_fsmonitor` for a testable runner and core types.
- Initial version: `0.1.0`.
- No CLI arguments are needed for normal Unison invocation.
- Default backend mode is `auto`.
- Configuration is environmental:

| Variable | Values | Default | Purpose |
| --- | --- | --- | --- |
| `UNISON_FSMONITOR_BACKEND` | `auto`, `watchman`, `notify` | `auto` | Choose or require backend |
| `UNISON_FSMONITOR_WATCHMAN` | executable path | unset | Override discovery executable |
| `WATCHMAN_SOCK` | endpoint path | unset | Connect to a known daemon |
| `RUST_LOG` | filter expression | unset | Enable stderr diagnostics |

Invalid startup configuration goes to stderr. After protocol exchange begins, fatal errors also send percent-encoded `ERROR` to stdout when stdout remains writable.

### Protocol V1 codec

Lines contain an ASCII command followed by space-separated percent-encoded byte arguments. These bytes may remain unescaped:

```text
A-Z a-z 0-9 - _ . ~ ! * ' ( ) ; : @ & = + $ , / ? # [ ]
```

Encode every other byte as uppercase `%HH`. Decode uppercase or lowercase hexadecimal. Reject malformed and incomplete escapes without panicking.

On Unix, use `OsStringExt`/`OsStrExt` for lossless path-byte conversion. On Windows, use platform Unicode paths and reject values that cannot be represented without loss. Replica IDs are opaque byte strings, never path fragments.

### Commands

| Input | Behavior | Output |
| --- | --- | --- |
| `VERSION 1` | Confirm V1 without initializing a backend | `VERSION 1` |
| `DEBUG` | Enable debug diagnostics on stderr | none |
| `START <replica> <fspath> <path>` | Set scan context; cover `fspath/path` | `OK` after watch activation |
| `DIR <path1>` | Cover `fspath/path/path1` | `OK` after coverage |
| `LINK <path1>` | Resolve followed link and cover target | `OK` after coverage |
| `DONE` | End scan context | none |
| `WAIT <replica>` | Register asynchronous interest | `CHANGES <replica>` when dirty |
| `CHANGES <replica>` | Atomically drain pending paths | `RECURSIVE <path>` lines, then `DONE` |
| `RESET <replica>` | Remove replica state and ownership | none |

Returned `RECURSIVE` paths are relative to `fspath`. A followed-target event is reported through its link path inside the replica, never through the outside target.

Any non-`WAIT` input clears the complete wait set first. If a waited replica is already dirty, notify immediately. When an event dirties waited replicas, emit one `CHANGES <replica>` per dirty waited replica, flush once, and clear the wait set.

Unknown commands, bad arity, unsupported version, invalid encoding/path, or invalid state send `ERROR <message>`, flush, log detail to stderr, and exit non-zero. Never log and continue after failure of a command that expects `OK`; that would deadlock Unison.

### State model

One Tokio task owns protocol state and stdout:

```rust
struct Monitor<B, W> {
    backend: B,
    writer: W,
    replicas: HashMap<ReplicaId, Replica>,
    active_scan: Option<ScanContext>,
    waiting: HashSet<ReplicaId>,
    watches: WatchRegistry,
}
```

A `Replica` stores ID, canonical `fspath`, current scan base, logical watch ownership, followed-link mappings, deterministic deduplicated pending paths, and a generation number. `DIR` and `LINK` require an active scan. New `START` closes stale scan context. `DONE` is harmless if already closed.

Event rules:

- Normalize backend messages to changed, rescan-required, watch-failed, and backend-failed.
- Map to logical replica paths before updating pending state.
- Drop descendants when an ancestor is already pending.
- Cap pending paths; collapse to empty relative path (whole replica) on overflow.
- Fresh instance, recrawl, queue overflow, and uncertain recovery also queue empty relative path.
- `CHANGES` swaps out the pending set before writing. Concurrent events enter the replacement.
- Sort output deterministically.
- Failed stdout writes terminate the process.

### Backend interface and registry

Use an asynchronous, mockable backend interface:

```rust
#[async_trait]
trait Backend: Send {
    async fn watch(&mut self, request: WatchRequest) -> Result<BackendWatch>;
    async fn unwatch(&mut self, watch: BackendWatch) -> Result<()>;
    async fn shutdown(&mut self);
}
```

`WatchRequest` carries logical watch ID, normalized path, role, replica generation, and path mapping. `BackendWatch` is opaque. Cleanup uses that handle, never a reconstructed path. Backend callbacks enter a bounded channel; channel overflow becomes whole-replica rescan.

The registry owns physical lifetimes:

```rust
struct WatchRegistry {
    physical: HashMap<PhysicalWatchKey, PhysicalWatch>,
    logical_to_physical: HashMap<LogicalWatchId, PhysicalWatchKey>,
}

struct PhysicalWatch {
    handle: BackendWatch,
    owners: HashSet<LogicalWatchId>,
}
```

Reuse exact physical watches, add logical owners, and unwatch only after the last owner leaves. Store mapping per owner because shared followed targets can map to different replica paths. Tag events with generation and ignore late events after `RESET`.

### Path normalization

- Existing directory: recursively watch it.
- Existing file: watch its parent and filter/map the filename.
- Missing path: watch nearest existing ancestor and preserve missing suffix for filtering/mapping.
- Followed link: watch resolved target but report the link's replica-relative path.
- Canonicalize only existing physical prefixes.
- Reject logical `..` escape from `fspath`.
- Store actual physical key and opaque backend handle for cleanup.

This explicitly fixes file-root unwatch errors and shared followed-link cleanup.

## Watchman backend

### Startup selection

Delay selection until first `START` so `VERSION` works even without a daemon. In `auto` mode try:

1. `WATCHMAN_SOCK`.
2. `UNISON_FSMONITOR_WATCHMAN`.
3. Sibling `watchman`.
4. `watchman` on `PATH`.

Selection requires connection plus a version request. If all attempts fail before any watch exists, `auto` selects native notifications. Forced `watchman` mode returns a fatal `START` error. Diagnostics go only to stderr.

### Subscription behavior

- Resolve normalized path through `Client::resolve_root`.
- Apply returned relative root.
- Use byte-name fields on Unix where possible.
- Retain subscription and pump task in the opaque handle.
- Process the initial result like any other batch.
- Fresh instance queues whole-replica rescan.
- State enter/leave is logged but not itself a change.
- Cancellation is watch failure.
- Empty file lists are valid.
- Convert results to physical paths, then route through logical mappings.

### Reset and recovery

On last owner removal, stop the pump and cancel the subscription with a bounded timeout. Treat “already absent” as successful cleanup. Tests inspect daemon subscription state after `RESET` and process exit.

Never hot-switch after activation. On connection loss:

1. Mark every owned replica root pending.
2. Pause new commands that require `OK`.
3. Reconnect and resubscribe after 100 ms, 500 ms, and 2 s.
4. Keep conservative root changes after successful recovery.
5. After exhaustion, send `ERROR`, flush, and exit.

Recovery counts/delays are injectable in tests, not first-release public configuration.

## Native backend

- Use `notify` recursively.
- Use the common path normalizer and registry.
- Map create, modify, metadata, remove, rename, and unknown events conservatively.
- Rename reports old and new paths when known, otherwise a safe ancestor.
- Callback/platform overflow queues whole-replica rescan.
- Runtime watcher failure is fatal; do not hot-switch.
- `DIR` may be bookkeeping-only when recursive root coverage is proven.
- `LINK` creates or shares a physical target watch and maps changes back to link path.
- Pass the same common event suite as the Watchman backend.

## Implementation phases

### Phase 0 — clean baseline

- [ ] Remove or replace stable-incompatible rustfmt options.
- [ ] Format existing code.
- [ ] Fix existing clippy failures without broad allows.
- [ ] Give root-discovery fixtures local `.watchmanconfig` files.
- [ ] Run failing tests alone, then their targets, then the workspace.

Exit:

```sh
cargo build --workspace
cargo test --workspace
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
```

Stop if baseline cleanup requires a public daemon behavior change; isolate and review that separately.

### Phase 1 — extract `watchman-client`

- [ ] Add crate to members/default members.
- [ ] Move client, expression, field, PDU, example, and client-test code.
- [ ] Split named-pipe client from server.
- [ ] Add path dependency from daemon.
- [ ] Import shared types instead of duplicating them.
- [ ] Add compatibility re-exports.
- [ ] Update macro paths and doctests.
- [ ] Add old/new import compile fixtures.

Exit:

```sh
cargo test -p watchman-client
cargo test -p watchman
cargo test --doc -p watchman-client
cargo test --doc -p watchman
cargo check --workspace
```

Never resolve cycles by depending back on the daemon.

### Phase 2 — harden client

- [ ] Add `Endpoint` and platform-neutral discovery.
- [ ] Preserve/deprecate Unix compatibility method.
- [ ] Wire Unix and Windows transport modules.
- [ ] Deliver task failures to every consumer.
- [ ] Clean failed subscription registration.
- [ ] Add frame-size limit and interleaving tests.
- [ ] Add Windows CI for named-pipe client and daemon tests.
- [ ] Correct transport documentation.

Exit: client tests, daemon tests, workspace tests, and platform-specific named-pipe tests pass.

### Phase 3 — protocol core with fake backend

- [ ] Add `unison-fsmonitor` crate and binary.
- [ ] Implement byte codec and typed commands/responses.
- [ ] Implement one-owner stdout writer.
- [ ] Implement monitor, replica, scan, wait, pending, and generation state.
- [ ] Implement fake backend, registry, and normalization.
- [ ] Add process-level protocol harness.

Required cases include all command arities, encoding edge cases, acknowledgement timing, watch failure, invalid state, wait-before/change-before, multiple replicas, wait cancellation, drain races, coalescing, overflow, idempotent reset, late events, shared watches, and broken stdout.

Exit:

```sh
cargo test -p unison-fsmonitor --lib
cargo test -p unison-fsmonitor --test protocol_process
cargo clippy -p unison-fsmonitor --all-targets -- -D warnings
```

### Phase 4 — Watchman backend

- [ ] Implement lazy selection/discovery.
- [ ] Resolve, subscribe, pump, map, and cancel.
- [ ] Handle initial/fresh/state/cancel/loss messages.
- [ ] Implement conservative bounded recovery.
- [ ] Cover directory, file, missing path, and followed link.
- [ ] Prove reset and exit remove subscriptions.

Exit:

```sh
cargo test -p unison-fsmonitor --test watchman_e2e -- --test-threads=1
cargo test -p watchman-client
cargo test -p watchman
```

If a successful subscription omits a class of change, fix daemon/client correctness instead of adding sleeps or polling.

### Phase 5 — native fallback

- [ ] Implement recursive native watches.
- [ ] Map event kinds and overflow.
- [ ] Cover files, missing paths, links, sharing, and cleanup.
- [ ] Prove auto fallback occurs only before activation.
- [ ] Prove runtime backend failure is fatal.

Exit:

```sh
UNISON_FSMONITOR_BACKEND=notify cargo test -p unison-fsmonitor --test notify_e2e -- --test-threads=1
cargo test -p unison-fsmonitor
```

### Phase 6 — real process acceptance

- [ ] Start isolated daemon and helper processes.
- [ ] Assert protocol-only stdout.
- [ ] Exercise create, write, metadata, rename, delete, nested directory, file root, missing path, and followed link.
- [ ] Exercise two replicas, independent drains, and resets.
- [ ] Exercise daemon restart, recovery, and exhausted recovery.
- [ ] Add real-Unison test gated by `UNISON_BIN` locally.
- [ ] Run real-Unison acceptance in Linux/macOS CI with forced Watchman and forced native modes.
- [ ] Prove a change synchronizes under `-repeat watch` without restarting Unison.

Exit:

```sh
cargo test -p unison-fsmonitor --test watchman_e2e -- --test-threads=1
cargo test -p unison-fsmonitor --test notify_e2e -- --test-threads=1
UNISON_BIN="$(command -v unison)" cargo test -p unison-fsmonitor --test unison_e2e -- --ignored --test-threads=1
```

Direct protocol success is insufficient if Unison cannot find the helper or stays in scan mode.

### Phase 7 — CI, packaging, and documentation

- [ ] Register both new packages in release configuration and manifest at `0.1.0`.
- [ ] Add helper build with the daemon's Linux/macOS target matrix.
- [ ] Put both binaries and `LICENSE` in every archive.
- [ ] Install both binaries in the package formula.
- [ ] Add snapshot archive-content and executable smoke tests.
- [ ] Update README and API, architecture, configuration, getting-started, testing, troubleshooting, development, and index docs.
- [ ] Document crate migration, installation, helper/daemon discovery, fallback, logging, watch limits, recovery, and support matrix.
- [ ] Replace inaccurate Windows statements with separately tested daemon/client/helper/artifact status.
- [ ] Preserve applicable copyright/license notices for moved or incorporated code.

Install/release exit:

```sh
cargo install --path crates/watchman --root /tmp/watchman-rs-install
cargo install --path crates/unison-fsmonitor --root /tmp/watchman-rs-install
/tmp/watchman-rs-install/bin/watchman --version
test -x /tmp/watchman-rs-install/bin/unison-fsmonitor
goreleaser release --snapshot --clean
```

Inspect each archive automatically and execute both unpacked binaries.

## Test matrix

### Common filesystem cases

| Case | Minimum safe report |
| --- | --- |
| Create file | File or ancestor |
| Modify content | File or ancestor |
| Change metadata | Path or ancestor |
| Delete | Deleted path or parent |
| Rename inside root | Both paths or nearest common ancestor |
| Move in | New path or parent |
| Move out | Old path or parent |
| New nested tree | New directory or ancestor |
| Watched file root | File relative to replica |
| Previously missing path appears | Intended path or watched ancestor |
| Followed target changes | Link path inside replica |
| Overflow/recrawl/fresh | Empty path for whole replica |

Run the common suite against fake, native, and Watchman backends where meaningful. Tests accept conservative ancestors but reject absolute/outside paths and empty results after a known ordinary event.

### Timing and isolation

- Prefer readiness/acknowledgement/state polling over fixed sleeps.
- Give every process a bounded timeout and kill-on-drop guard.
- Serialize tests that mutate `WATCHMAN_SOCK`, `PATH`, or helper backend variables.
- Give every test unique runtime directory, endpoint, state/log files, and root marker.
- Never attach to a user's daemon by accident.

### CI support matrix

| Job | Linux | macOS | Windows |
| --- | --- | --- | --- |
| Stable fmt/clippy | required | no | no |
| Workspace build/test | required | required | required |
| Unix client | required | required | n/a |
| Named-pipe daemon/client | n/a | n/a | required |
| Native helper | required | required | required where stable |
| Watchman helper | required | required | required before support claim |
| Real Unison | required | required | deferred with artifact |
| Release snapshot | required | required | deferred |

Windows can remain non-release-blocking only while docs call it work in progress and no artifact is published.

## Packaging and compatibility

First feature release:

- Publish both new packages at `0.1.0`.
- Use version plus local path for workspace dependencies.
- Keep old `watchman` client imports working.
- Ship generic `unison-fsmonitor` only; do not guess version-specific symlinks.
- Put daemon and helper in the same archive/formula.

After at least one release, separately decide whether to remove compatibility re-exports. The helper executable name, V1 behavior, environment names, encoding, and stdout are public compatibility surfaces from day one.

## Documentation requirements

Docs must directly answer:

1. Install both binaries on every machine where Unison runs a local replica.
2. Put `unison-fsmonitor` beside Unison or on `PATH`.
3. Explain helper discovery of Watchman: endpoint, explicit executable, sibling, then `PATH`.
4. Explain startup fallback and how to force either backend.
5. State that logs use stderr and stdout is protocol-only.
6. Show a bounded `-repeat watch` verification.
7. Separate daemon transport, client transport, helper backend, CI, and artifact support by platform.

Do not require copying code or binaries from outside this workspace. This workspace must build every declared artifact.

## Observability and robustness

- Use structured `tracing` to stderr.
- Log backend selection/fallback, watch add/remove, subscription start/cancel, overflow, fresh instance, recovery, and fatal transition.
- `DEBUG` raises logging without stdout.
- Bound line size, arguments, decoded bytes, BSER frames, backend channels, and pending paths.
- Never use replica IDs as paths.
- Never invoke a shell for executable discovery.
- Resolve sibling binaries from `current_exe` and exact names.
- Do not log raw protocol payloads or complete environment data.
- Review unsafe Windows handle ownership after the transport split.

## Risks and mitigations

| Risk | Mitigation |
| --- | --- |
| Macro/import breakage during extraction | Compatibility re-exports and compile fixtures |
| Ack precedes watch activation | Backend future completes before writer receives `OK` |
| Event races with drain | Swap pending set before output |
| Shared target removed early | Logical-owner reference counts |
| File cleanup uses wrong path | Store opaque normalized backend handle |
| Watchman disconnect creates gap | Root dirtying, bounded resubscribe, fatal exhaustion |
| Native queue overflow loses events | Convert overflow to whole-replica rescan |
| Logs corrupt protocol | Single stdout writer and process assertions |
| Ambient markers alter tests | Fixture-local root markers |
| Platform claim exceeds behavior | Separate support dimensions and release gates |
| Archive omits helper | Snapshot content/install smoke tests |

## Commit sequence

1. Baseline format/clippy/test isolation.
2. Empty client crate and workspace wiring.
3. Module/example/test moves and compatibility exports.
4. Endpoint/transport split.
5. Client reliability.
6. Empty helper crate and codec.
7. Protocol state machine and fake backend.
8. Registry and path normalization.
9. Watchman backend.
10. Native backend.
11. Real-Unison and recovery acceptance.
12. CI matrix.
13. Packaging and install smoke tests.
14. Documentation.

Every commit must compile and pass relevant tests; do not leave moves dependent on a later repair commit.

## Final verification

```sh
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo build --workspace
cargo test --workspace
cargo test --doc --workspace
cargo test -p watchman-client
cargo test -p unison-fsmonitor --test protocol_process
cargo test -p unison-fsmonitor --test watchman_e2e -- --test-threads=1
cargo test -p unison-fsmonitor --test notify_e2e -- --test-threads=1
```

With Unison:

```sh
UNISON_BIN="$(command -v unison)" cargo test -p unison-fsmonitor --test unison_e2e -- --ignored --test-threads=1
```

Installation and release:

```sh
cargo install --path crates/watchman --root /tmp/watchman-rs-install
cargo install --path crates/unison-fsmonitor --root /tmp/watchman-rs-install
test -x /tmp/watchman-rs-install/bin/watchman
test -x /tmp/watchman-rs-install/bin/unison-fsmonitor
goreleaser release --snapshot --clean
```

## Definition of done

- [ ] All eight phases meet their exit conditions.
- [ ] Existing stable gates are fixed, not weakened.
- [ ] `watchman-client` is independent of daemon implementation.
- [ ] Old client imports work for the transition release.
- [ ] Unix socket and Windows named-pipe client paths have platform tests.
- [ ] Every V1 command and error path has a process test.
- [ ] Both backends pass the common event matrix.
- [ ] File roots, missing paths, links, sharing, reset, and late events are covered.
- [ ] Fresh instance, cancellation, disconnect, recovery, and recovery exhaustion are covered.
- [ ] Real Unison remains in watch mode on Linux and macOS.
- [ ] CI is green on the declared matrix.
- [ ] Archives/installations include both binaries.
- [ ] Documentation accurately describes discovery, fallback, logging, troubleshooting, and platform status.
- [ ] No stdout exists outside the protocol writer.
- [ ] The workspace is self-contained for source dependencies and runtime steps.
</file>

<file path=".scratch/production-readiness/issues/01-bound-daemon-request-frames.md">
# 01 — Bound daemon request frames

**What to build:** The owner-only daemon rejects oversized JSON and BSER requests before their declared bodies can consume unbounded memory, while valid requests continue to work normally.

**Blocked by:** None — can start immediately.

**Status:** resolved

- [x] Each JSON, BSER V1, and BSER V2 request frame has an inclusive 16 MiB wire-size limit; malformed, overflowing, or oversized declarations close only that connection before body allocation.
- [x] Focused parser coverage checks the exact boundary and an oversized declaration, and one daemon socket test proves a valid request still succeeds after an oversized peer is rejected.
</file>

<file path=".scratch/production-readiness/issues/02-bound-helper-protocol-input.md">
# 02 — Bound helper protocol input

**What to build:** `unison-fsmonitor` stops reading an overlong V1 command without first buffering the entire unterminated line, so malformed input cannot grow the helper indefinitely.

**Blocked by:** None — can start immediately.

**Status:** resolved

- [x] The existing 64 KiB V1 line limit is enforced while bytes arrive, including when no newline is ever sent.
- [x] A process-level check proves an overlong line fails with bounded memory while ordinary V1 commands and the existing conservative overflow behaviour still work.
</file>

<file path=".scratch/production-readiness/issues/03-bound-subscription-delivery.md">
# 03 — Bound subscription delivery

**What to build:** A slow daemon session or Rust-client subscription reaches a bounded, explicit terminal outcome instead of accumulating notifications without limit or appearing lossless after events are discarded.

**Blocked by:** None — can start immediately.

**Status:** resolved

- [x] Daemon unilateral delivery is capped at 256 pending envelopes per session; exceeding the cap terminates only that slow session and leaves healthy sessions usable.
- [x] Each Rust-client subscription admits at most 256 pending data notifications plus a reserved terminal notification; overflow ends that subscription with `SubscriptionData::Canceled` after already accepted notifications are drained.
- [x] Focused tests exercise daemon-session and client-subscription overload without adding a new queue abstraction or test framework.
</file>

<file path=".scratch/production-readiness/issues/04-ignore-unusable-convenience-state.md">
# 04 — Ignore unusable convenience state

**What to build:** Optional persisted protocol state never prevents the daemon from starting: unreadable, corrupt, or unsupported state is skipped with a warning and can be removed safely by the operator.

**Blocked by:** None — can start immediately.

**Status:** resolved

- [x] Restore accepts the current state version and skips unreadable, corrupt, or unsupported versions without partially restoring them or failing daemon startup.
- [x] Tests and user guidance describe the state file as disposable best-effort convenience state; crash-durability, backups, and transactional mutation rollback remain out of scope.

## Progress

- [x] Implementation and verification completed.
- [x] Independent code review completed.
- [x] README guidance requested by review added.
- [x] Independent code review approved.
- [x] Approved changes committed.
</file>

<file path=".scratch/production-readiness/issues/05-stabilize-real-unison-acceptance.md">
# 05 — Stabilize real-Unison acceptance

**What to build:** The real-Unison multi-replica acceptance flow passes reliably in the full workspace gate without using timing sleeps as correctness synchronization.

**Blocked by:** None — can start immediately.

**Status:** resolved

- [x] The second native replica is synchronized through the V1 `WAIT` command before its events are drained.
- [x] Repeated isolated runs and the full workspace test command pass on the supported CI hosts without timing-only retries.
</file>

<file path=".scratch/production-readiness/issues/06-enforce-owner-only-runtime-sockets.md">
# 06 — Enforce owner-only runtime sockets

**What to build:** A Linux or macOS daemon launched for the supported single-user mode can be controlled only through a runtime socket owned by that same user.

**Blocked by:** None — can start immediately.

**Status:** resolved

- [x] Default, explicit-path, and inherited-listener startup reject a socket or runtime directory that is not owned by the effective user or grants group/other write access.
- [x] Configuration requesting group, other, or secondary-group access fails startup clearly; an owner-only startup and client request still succeed.
</file>

<file path=".scratch/production-readiness/issues/07-make-diagnostics-safe-to-share.md">
# 07 — Make diagnostics safe to share

**What to build:** Users have one supported diagnostic command whose output can be shared without exposing raw configuration, environment values, logs, state files, command arguments, or full local paths.

**Blocked by:** None — can start immediately.

**Status:** resolved

- [x] `watchman diag` retains useful health and failure summaries while representative secrets and identifying path prefixes are absent from its output.
- [x] Non-Facebook `watchman rage` does not collect raw local state and directs users to `watchman diag`; launch-facing documentation does the same.
</file>

<file path="crates/serde_bser/src/de/mod.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

mod bunser;
mod map;
mod read;
mod reentrant;
mod seq;
mod template;
#[cfg(test)]
mod test;
mod variant;

use std::io;
use std::str;

use serde::de;
use serde::forward_to_deserialize_any;

pub use self::bunser::Bunser;
pub use self::bunser::PduInfo;
pub use self::read::DeRead;
pub use self::read::Reference;
pub use self::read::SliceRead;
use self::reentrant::ReentrantLimit;
use crate::errors::*;
use crate::header::*;

pub struct Deserializer<R> {
    bunser: Bunser<R>,
    pdu_info: PduInfo,
    remaining_depth: ReentrantLimit,
}

macro_rules! make_visit_num {
    ($fn:ident, $next:ident) => {
        #[inline]
        fn $fn<V>(&mut self, visitor: V) -> Result<V::Value>
        where
            V: de::Visitor<'de>,
        {
            visitor.$fn(self.bunser.$next()?)
        }
    };
}

fn from_trait<'de, R, T>(read: R) -> Result<T>
where
    R: DeRead<'de>,
    T: de::Deserialize<'de>,
{
    let mut d = Deserializer::new(read)?;
    let value = de::Deserialize::deserialize(&mut d)?;

    // Make sure we saw the expected length.
    d.end()?;
    Ok(value)
}

pub fn from_slice<'de, T>(slice: &'de [u8]) -> Result<T>
where
    T: de::Deserialize<'de>,
{
    from_trait(SliceRead::new(slice))
}

pub fn from_reader<R, T>(rdr: R) -> Result<T>
where
    R: io::Read,
    T: de::DeserializeOwned,
{
    from_trait(read::IoRead::new(rdr))
}

impl<'de, R> Deserializer<R>
where
    R: DeRead<'de>,
{
    pub fn new(read: R) -> Result<Self> {
        let mut bunser = Bunser::new(read);
        let pdu_info = bunser.read_pdu()?;
        Ok(Deserializer {
            bunser,
            pdu_info,
            remaining_depth: ReentrantLimit::new(128),
        })
    }

    /// This method must be called after a value has been fully deserialized.
    pub fn end(&self) -> Result<()> {
        self.bunser.end(&self.pdu_info)
    }

    #[inline]
    pub fn capabilities(&self) -> u32 {
        self.pdu_info.bser_capabilities
    }

    fn parse_value<V>(&mut self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        match self.bunser.peek()? {
            BSER_ARRAY => {
                let guard = self.remaining_depth.acquire("array")?;
                self.bunser.discard();
                let nitems = self.bunser.check_next_int()?;

                visitor.visit_seq(seq::SeqAccess::new(self, nitems as usize, &guard))
            }
            BSER_OBJECT => {
                let guard = self.remaining_depth.acquire("object")?;
                self.bunser.discard();
                let nitems = self.bunser.check_next_int()?;

                visitor.visit_map(map::MapAccess::new(self, nitems as usize, &guard))
            }
            BSER_TRUE => self.visit_bool(visitor, true),
            BSER_FALSE => self.visit_bool(visitor, false),
            BSER_NULL => self.visit_unit(visitor),
            BSER_BYTESTRING => self.visit_bytestring(visitor),
            BSER_UTF8STRING => self.visit_utf8string(visitor),
            BSER_TEMPLATE => {
                let guard = self.remaining_depth.acquire("template")?;
                self.bunser.discard();

                // TODO: handle possible IO interruption better here -- will
                // probably need some intermediate states.
                let keys = self.template_keys()?;
                let nitems = self.bunser.check_next_int()?;
                let template = template::Template::new(self, keys, nitems as usize, &guard);
                visitor.visit_seq(template)
            }
            BSER_REAL => self.visit_f64(visitor),
            BSER_INT8 => self.visit_i8(visitor),
            BSER_INT16 => self.visit_i16(visitor),
            BSER_INT32 => self.visit_i32(visitor),
            BSER_INT64 => self.visit_i64(visitor),
            ch => Err(Error::DeInvalidStartByte {
                kind: "next item".into(),
                byte: ch,
            }),
        }
    }

    make_visit_num!(visit_i8, next_i8);
    make_visit_num!(visit_i16, next_i16);
    make_visit_num!(visit_i32, next_i32);
    make_visit_num!(visit_i64, next_i64);
    make_visit_num!(visit_f64, next_f64);

    fn template_keys(&mut self) -> Result<Vec<template::Key<'de>>> {
        // The list of keys is actually an array, so just use the deserializer
        // to process it.
        de::Deserialize::deserialize(self)
    }

    fn visit_bytestring<V>(&mut self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        self.bunser.discard();
        let len = self.bunser.check_next_int()?;
        match self.bunser.read_bytes(len)? {
            Reference::Borrowed(s) => visitor.visit_borrowed_bytes(s),
            Reference::Copied(s) => visitor.visit_bytes(s),
        }
    }

    fn visit_utf8string<V>(&mut self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        self.bunser.discard();
        let len = self.bunser.check_next_int()?;
        match self
            .bunser
            .read_bytes(len)?
            .map_result(str::from_utf8)
            .map_err(Error::de_reader_error)?
        {
            Reference::Borrowed(s) => visitor.visit_borrowed_str(s),
            Reference::Copied(s) => visitor.visit_str(s),
        }
    }

    #[inline]
    fn visit_bool<V>(&mut self, visitor: V, value: bool) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        self.bunser.discard();
        visitor.visit_bool(value)
    }

    #[inline]
    fn visit_unit<V>(&mut self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        self.bunser.discard();
        visitor.visit_unit()
    }
}

impl<'de, R> de::Deserializer<'de> for &mut Deserializer<R>
where
    R: DeRead<'de>,
{
    type Error = Error;

    #[inline]
    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        self.parse_value(visitor)
    }

    /// Parse a `null` as a None, and anything else as a `Some(...)`.
    #[inline]
    fn deserialize_option<V>(self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        match self.bunser.peek()? {
            BSER_NULL => {
                self.bunser.discard();
                visitor.visit_none()
            }
            _ => visitor.visit_some(self),
        }
    }

    #[inline]
    fn deserialize_newtype_struct<V>(self, _name: &str, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        // This is e.g. E(T). Ignore the E.
        visitor.visit_newtype_struct(self)
    }

    /// Parse an enum as an object like {key: value}, or a unit variant as just
    /// a value.
    #[inline]
    fn deserialize_enum<V>(
        self,
        name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        match self.bunser.peek()? {
            BSER_BYTESTRING | BSER_UTF8STRING => {
                visitor.visit_enum(variant::UnitVariantAccess::new(self))
            }
            BSER_OBJECT => {
                let guard = self
                    .remaining_depth
                    .acquire(format!("object-like enum '{}'", name))?;
                self.bunser.discard();
                // For enum variants the object must have exactly one entry
                // (named the variant, but serde will perform that check).
                let nitems = self.bunser.check_next_int()?;
                if nitems != 1 {
                    return Err(de::Error::invalid_value(
                        de::Unexpected::Signed(nitems),
                        &"integer `1`",
                    ));
                }
                visitor.visit_enum(variant::VariantAccess::new(self, &guard))
            }
            ch => Err(Error::DeInvalidStartByte {
                kind: format!("enum '{}'", name),
                byte: ch,
            }),
        }
    }

    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 u8 u16 u32 u64 f32 f64 char str string bytes
        byte_buf unit unit_struct seq tuple tuple_struct map struct identifier
        ignored_any
    }
}
</file>

<file path="crates/serde_bser/src/de/read.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#[cfg(feature = "debug_bytes")]
use std::fmt;
use std::io;
use std::result;

use anyhow::Context as _;
use anyhow::bail;
use byteorder::ByteOrder;
use byteorder::NativeEndian;

#[cfg(feature = "debug_bytes")]
macro_rules! debug_bytes {
    ($($arg:tt)*) => {
       eprint!($($arg)*);
    }
}

#[cfg(not(feature = "debug_bytes"))]
macro_rules! debug_bytes {
    ($($arg:tt)*) => {};
}

#[cfg(feature = "debug_bytes")]
struct ByteBuf<'a>(&'a [u8]);
#[cfg(feature = "debug_bytes")]
impl<'a> fmt::LowerHex for ByteBuf<'a> {
    fn fmt(&self, fmtr: &mut fmt::Formatter) -> result::Result<(), fmt::Error> {
        for byte in self.0 {
            let val = *byte;
            if (b'-'..=b'9').contains(&val)
                || val.is_ascii_uppercase()
                || val.is_ascii_lowercase()
                || val == b'_'
            {
                fmtr.write_fmt(format_args!("{}", val as char))?;
            } else {
                fmtr.write_fmt(format_args!(r"\x{:02x}", byte))?;
            }
        }
        Ok(())
    }
}

pub trait DeRead<'de> {
    /// read next byte (if peeked byte not discarded return it)
    fn next(&mut self) -> anyhow::Result<u8>;
    /// peek next byte (peeked byte should come in next and next_bytes unless discarded)
    fn peek(&mut self) -> anyhow::Result<u8>;
    /// how many bytes have been read so far.
    /// this doesn't include the peeked byte
    fn read_count(&self) -> usize;
    /// discard peeked byte
    fn discard(&mut self);
    /// read next byte (if peeked byte not discarded include it)
    fn next_bytes<'s>(
        &'s mut self,
        len: usize,
        scratch: &'s mut Vec<u8>,
    ) -> anyhow::Result<Reference<'de, 's, [u8]>>;
    /// read u32 as native endian
    fn next_u32(&mut self, scratch: &mut Vec<u8>) -> anyhow::Result<u32> {
        let bytes = self
            .next_bytes(4, scratch)
            .context("error while parsing u32")?
            .get_ref();
        Ok(NativeEndian::read_u32(bytes))
    }
}

pub struct SliceRead<'a> {
    slice: &'a [u8],
    index: usize,
}

impl<'a> SliceRead<'a> {
    pub fn new(slice: &'a [u8]) -> Self {
        SliceRead { slice, index: 0 }
    }
}

pub struct IoRead<R>
where
    R: io::Read,
{
    reader: R,
    read_count: usize,
    /// Temporary storage of peeked byte.
    peeked: Option<u8>,
}

impl<R> IoRead<R>
where
    R: io::Read,
{
    pub fn new(reader: R) -> Self {
        debug_bytes!("Read bytes:\n");
        IoRead {
            reader,
            read_count: 0,
            peeked: None,
        }
    }
}

impl<R> Drop for IoRead<R>
where
    R: io::Read,
{
    fn drop(&mut self) {
        debug_bytes!("\n");
    }
}

impl<'a> DeRead<'a> for SliceRead<'a> {
    fn next(&mut self) -> anyhow::Result<u8> {
        if self.index >= self.slice.len() {
            bail!("eof while reading next byte");
        }
        let ch = self.slice[self.index];
        self.index += 1;
        Ok(ch)
    }

    fn peek(&mut self) -> anyhow::Result<u8> {
        if self.index >= self.slice.len() {
            bail!("eof while peeking next byte");
        }
        Ok(self.slice[self.index])
    }

    #[inline]
    fn read_count(&self) -> usize {
        self.index
    }

    #[inline]
    fn discard(&mut self) {
        self.index += 1;
    }

    fn next_bytes<'s>(
        &'s mut self,
        len: usize,
        _scratch: &'s mut Vec<u8>,
    ) -> anyhow::Result<Reference<'a, 's, [u8]>> {
        // BSER has no escaping or anything similar, so just go ahead and return
        // a reference to the bytes.
        if self.index + len > self.slice.len() {
            bail!("eof while parsing bytes/string");
        }
        let borrowed = &self.slice[self.index..(self.index + len)];
        self.index += len;
        Ok(Reference::Borrowed(borrowed))
    }
}

impl<'de, R> DeRead<'de> for IoRead<R>
where
    R: io::Read,
{
    fn next(&mut self) -> anyhow::Result<u8> {
        match self.peeked.take() {
            Some(peeked) => Ok(peeked),
            None => {
                let mut buffer = [0; 1];
                self.reader.read_exact(&mut buffer)?;
                debug_bytes!("{:x}", ByteBuf(&buffer));
                self.read_count += 1;
                Ok(buffer[0])
            }
        }
    }

    fn peek(&mut self) -> anyhow::Result<u8> {
        match self.peeked {
            Some(peeked) => Ok(peeked),
            None => {
                let mut buffer = [0; 1];
                self.reader.read_exact(&mut buffer)?;
                debug_bytes!("{:x}", ByteBuf(&buffer));
                self.peeked = Some(buffer[0]);
                self.read_count += 1;
                Ok(buffer[0])
            }
        }
    }

    #[inline]
    fn read_count(&self) -> usize {
        match self.peeked {
            Some(_) => self.read_count - 1,
            None => self.read_count,
        }
    }

    #[inline]
    fn discard(&mut self) {
        self.peeked = None
    }

    fn next_bytes<'s>(
        &'s mut self,
        len: usize,
        scratch: &'s mut Vec<u8>,
    ) -> anyhow::Result<Reference<'de, 's, [u8]>> {
        scratch.resize(len, 0);
        let mut idx = 0;
        if self.peeked.is_some() {
            idx += 1;
        }
        if idx < len {
            self.reader.read_exact(&mut scratch[idx..len])?;
            debug_bytes!("{:x}", ByteBuf(&scratch[idx..len]));
            self.read_count += len - idx;
        }
        if let Some(peeked) = self.peeked.take() {
            scratch[0] = peeked;
        }
        Ok(Reference::Copied(&scratch[0..len]))
    }
}

#[derive(Debug)]
pub enum Reference<'b, 'c, T: ?Sized> {
    Borrowed(&'b T),
    Copied(&'c T),
}

impl<'b, 'c, T> Reference<'b, 'c, T>
where
    T: ?Sized,
{
    pub fn map_result<F, U, E>(self, f: F) -> anyhow::Result<Reference<'b, 'c, U>>
    where
        F: FnOnce(&T) -> result::Result<&U, E>,
        E: std::error::Error + Send + Sync + 'static,
        U: ?Sized + 'b + 'c,
    {
        match self {
            Reference::Borrowed(borrowed) => Ok(Reference::Borrowed(f(borrowed)?)),
            Reference::Copied(copied) => Ok(Reference::Copied(f(copied)?)),
        }
    }

    pub fn get_ref<'a>(&self) -> &'a T
    where
        'b: 'a,
        'c: 'a,
    {
        match *self {
            Reference::Borrowed(borrowed) => borrowed,
            Reference::Copied(copied) => copied,
        }
    }
}
</file>

<file path="crates/serde_bser/src/ser/mod.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

mod count_write;
#[cfg(test)]
mod test;

use std::convert::TryFrom;
use std::io;

use bytes::BufMut;
use serde::ser;
use serde::ser::Serialize;

use self::count_write::CountWrite;
use crate::errors::*;
use crate::header::*;

// How full must the buffer get before we start flushing it?
const HIGHWATER: usize = 4096;

pub fn serialize<W, T>(mut writer: W, value: T) -> Result<W>
where
    W: io::Write,
    T: ser::Serialize,
{
    serialize_with_header(&mut writer, &value, write_v2_header)?;
    Ok(writer)
}

pub fn serialize_v1<W, T>(mut writer: W, value: T) -> Result<W>
where
    W: io::Write,
    T: ser::Serialize,
{
    serialize_with_header(&mut writer, &value, write_v1_header)?;
    Ok(writer)
}

fn serialize_with_header<W, T, F>(writer: &mut W, value: &T, write_header: F) -> Result<()>
where
    W: io::Write,
    T: ser::Serialize + ?Sized,
    F: FnOnce(&mut W, usize) -> Result<()>,
{
    // For the PDU info we need to first count how many bytes it is going to be.
    let mut count_serializer = Serializer::new(CountWrite::new());
    value.serialize(&mut count_serializer)?;
    let count_write = count_serializer.finish()?;
    let count = count_write.count();

    // Now write out the first bits of PDU info.
    // TODO: make this tokio AsyncWrite compatible
    // TODO: support capabilities
    write_header(writer, count)?;

    // Finally, serialize the value
    let mut serializer = Serializer::new(writer);
    value.serialize(&mut serializer)?;
    serializer.finish()?;
    Ok(())
}

fn write_v1_header<W>(writer: &mut W, count: usize) -> Result<()>
where
    W: io::Write,
{
    let count = i32::try_from(count).map_err(|_| Error::SerCustom {
        msg: format!("BSER v1 payload too large for i32 length: {count}"),
    })?;
    writer.write_all(BSER_V1_HEADER)?;
    writer.write_all(&count.to_le_bytes())?;
    Ok(())
}

fn write_v2_header<W>(writer: &mut W, count: usize) -> Result<()>
where
    W: io::Write,
{
    writer.write_all(BSER_V2_HEADER)?;
    let mut serializer = Serializer::new(writer);
    count.serialize(&mut serializer)?;
    serializer.finish()?;
    Ok(())
}

pub struct Serializer<W> {
    writer: W,
    scratch: Vec<u8>,
    offset: usize,
}

/// If the value fits in the size specified by `$to`, call the `$put` function.
///
/// This works for all $val types except for `u64`.
macro_rules! maybe_put_int {
    ($self:ident, $val:expr, $to:ident, $put:ident) => {
        let min = $to::MIN as i64;
        let max = $to::MAX as i64;
        let val = $val as i64;
        if val >= min && val <= max {
            return $self.$put($val as $to);
        }
    };
}

impl<W> Serializer<W>
where
    W: io::Write,
{
    // Create a new BSER serializer without leading PDU info.
    fn new(writer: W) -> Self {
        Serializer {
            writer,
            scratch: Vec::with_capacity(HIGHWATER * 2),
            offset: 0,
        }
    }

    /// Write out any internally cached data through to the writer.
    #[inline]
    pub fn flush(&mut self) -> io::Result<()> {
        while self.offset < self.scratch.len() {
            match self.writer.write(&self.scratch[self.offset..]) {
                Ok(n) => self.offset += n,
                Err(ref e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            };
        }
        self.offset = 0;
        unsafe {
            self.scratch.set_len(0);
        }
        Ok(())
    }

    /// Finish writing any buffered data and unwrap the inner `Write`.
    pub fn finish(mut self) -> io::Result<W> {
        self.flush()?;
        Ok(self.writer)
    }

    /// Try flushing any buffered data. If successful, unwrap the inner
    /// `Write`. On failure, return `Self` and the error.
    #[inline]
    pub fn try_finish(mut self) -> ::std::result::Result<W, (Self, io::Error)> {
        match self.flush() {
            Ok(()) => Ok(self.writer),
            Err(e) => Err((self, e)),
        }
    }

    #[inline]
    fn maybe_flush(&mut self) -> Result<()> {
        if self.scratch.len() > HIGHWATER {
            Ok(self.flush()?)
        } else {
            Ok(())
        }
    }

    #[inline]
    fn put_i8(&mut self, v: i8) {
        self.scratch.push(BSER_INT8);
        self.scratch.push(v as u8);
    }

    #[inline]
    fn put_i16(&mut self, v: i16) {
        maybe_put_int!(self, v, i8, put_i8);
        self.scratch.push(BSER_INT16);
        #[cfg(target_endian = "little")]
        self.scratch.put_i16_le(v);
        #[cfg(target_endian = "big")]
        self.scratch.put_i16(v);
    }

    #[inline]
    fn put_i32(&mut self, v: i32) {
        maybe_put_int!(self, v, i16, put_i16);
        self.scratch.push(BSER_INT32);
        #[cfg(target_endian = "little")]
        self.scratch.put_i32_le(v);
        #[cfg(target_endian = "big")]
        self.scratch.put_i32(v);
    }

    #[inline]
    fn put_i64(&mut self, v: i64) {
        maybe_put_int!(self, v, i32, put_i32);
        self.scratch.push(BSER_INT64);
        #[cfg(target_endian = "little")]
        self.scratch.put_i64_le(v);
        #[cfg(target_endian = "big")]
        self.scratch.put_i64(v);
    }
}

macro_rules! write_val {
    ($self:ident, $val:expr) => {{
        $self.maybe_flush()?;
        $self.scratch.push($val);
        Ok(())
    }};
    ($self:ident, $val:expr, $put:ident) => {{
        $self.maybe_flush()?;
        $self.$put($val);
        Ok(())
    }};
}

impl<'a, W> ser::Serializer for &'a mut Serializer<W>
where
    W: io::Write,
{
    type Ok = ();
    type Error = Error;

    type SerializeSeq = Compound<'a, W>;
    type SerializeTuple = Compound<'a, W>;
    type SerializeTupleStruct = Compound<'a, W>;
    type SerializeTupleVariant = Compound<'a, W>;
    type SerializeMap = Compound<'a, W>;
    type SerializeStruct = Compound<'a, W>;
    type SerializeStructVariant = Compound<'a, W>;

    #[inline]
    fn serialize_bool(self, value: bool) -> Result<()> {
        if value {
            write_val!(self, BSER_TRUE)
        } else {
            write_val!(self, BSER_FALSE)
        }
    }

    #[inline]
    fn serialize_i8(self, v: i8) -> Result<()> {
        write_val!(self, v, put_i8)
    }

    #[inline]
    fn serialize_i16(self, v: i16) -> Result<()> {
        write_val!(self, v, put_i16)
    }

    #[inline]
    fn serialize_i32(self, v: i32) -> Result<()> {
        write_val!(self, v, put_i32)
    }

    #[inline]
    fn serialize_i64(self, v: i64) -> Result<()> {
        write_val!(self, v, put_i64)
    }

    #[inline]
    fn serialize_u8(self, v: u8) -> Result<()> {
        maybe_put_int!(self, v, i8, serialize_i8);
        self.serialize_i16(v as i16)
    }

    #[inline]
    fn serialize_u16(self, v: u16) -> Result<()> {
        maybe_put_int!(self, v, i16, serialize_i16);
        self.serialize_i32(v as i32)
    }

    #[inline]
    fn serialize_u32(self, v: u32) -> Result<()> {
        maybe_put_int!(self, v, i32, serialize_i32);
        self.serialize_i64(v as i64)
    }

    #[inline]
    fn serialize_u64(self, v: u64) -> Result<()> {
        // maybe_put_int! doesn't work for u64 because it converts to i64
        // internally.
        if v > (i64::MAX as u64) {
            Err(Error::SerU64TooBig { v })
        } else {
            self.serialize_i64(v as i64)
        }
    }

    #[inline]
    fn serialize_f32(self, v: f32) -> Result<()> {
        self.serialize_f64(v as f64)
    }

    #[inline]
    fn serialize_f64(self, v: f64) -> Result<()> {
        self.maybe_flush()?;
        self.scratch.push(BSER_REAL);
        #[cfg(target_endian = "little")]
        self.scratch.put_f64_le(v);
        #[cfg(target_endian = "big")]
        self.scratch.put_f64(v);
        Ok(())
    }

    #[inline]
    fn serialize_char(self, v: char) -> Result<()> {
        self.serialize_str(&v.to_string())
    }

    #[inline]
    fn serialize_str(self, v: &str) -> Result<()> {
        self.maybe_flush()?;
        self.scratch.push(BSER_UTF8STRING);
        self.put_i64(v.len() as i64);
        self.scratch.extend_from_slice(v.as_bytes());
        Ok(())
    }

    #[inline]
    fn serialize_bytes(self, v: &[u8]) -> Result<()> {
        self.maybe_flush()?;
        self.scratch.push(BSER_BYTESTRING);
        self.put_i64(v.len() as i64);
        self.scratch.extend_from_slice(v);
        Ok(())
    }

    #[inline]
    fn serialize_unit(self) -> Result<()> {
        write_val!(self, BSER_NULL)
    }

    #[inline]
    fn serialize_unit_struct(self, _name: &'static str) -> Result<()> {
        self.serialize_unit()
    }

    #[inline]
    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
    ) -> Result<()> {
        self.serialize_str(variant)
    }

    #[inline]
    fn serialize_newtype_struct<T>(self, _name: &'static str, value: &T) -> Result<()>
    where
        T: ?Sized + ser::Serialize,
    {
        // This is e.g. E(T). Ignore the E.
        value.serialize(self)
    }

    #[inline]
    fn serialize_newtype_variant<T>(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<()>
    where
        T: ?Sized + ser::Serialize,
    {
        use serde::ser::SerializeStruct;
        // This is e.g. E { N(T) }, where N is the variant.
        // Serialize this as {variant: value}
        let mut ser_struct = self.serialize_struct("", 1)?;
        ser_struct.serialize_field(variant, value)?;
        ser_struct.end()
    }

    #[inline]
    fn serialize_none(self) -> Result<()> {
        self.serialize_unit()
    }

    #[inline]
    fn serialize_some<T>(self, value: &T) -> Result<()>
    where
        T: ?Sized + ser::Serialize,
    {
        value.serialize(self)
    }

    #[inline]
    fn serialize_seq(self, len: Option<usize>) -> Result<Self::SerializeSeq> {
        match len {
            None => Err(Error::SerNeedSize { kind: "sequence" }),
            Some(len) => self.serialize_tuple(len),
        }
    }

    #[inline]
    fn serialize_tuple(self, len: usize) -> Result<Self::SerializeTuple> {
        // (A, B, C) etc. Serialize this as an array.
        self.maybe_flush()?;
        self.scratch.push(BSER_ARRAY);
        self.put_i64(len as i64);
        Ok(Compound { ser: self })
    }

    #[inline]
    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        len: usize,
    ) -> Result<Self::SerializeTupleStruct> {
        self.serialize_tuple(len)
    }

    #[inline]
    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Self::SerializeTupleVariant> {
        // This is e.g. E { N(A, B, C) }, where N is the variant. Serialize this
        // as { variant: [values] }.
        self.maybe_flush()?;
        self.scratch.push(BSER_OBJECT);
        self.put_i8(1);
        self.serialize_str(variant)?;
        self.serialize_tuple(len)
    }

    #[inline]
    fn serialize_map(self, len: Option<usize>) -> Result<Self::SerializeMap> {
        match len {
            None => Err(Error::SerNeedSize { kind: "map" }),
            Some(len) => self.serialize_struct("", len),
        }
    }

    #[inline]
    fn serialize_struct(self, _name: &'static str, len: usize) -> Result<Self::SerializeStruct> {
        self.maybe_flush()?;
        // BSER objects are serialized as <BSER_OBJECT><len>(<key><value>...).
        self.scratch.push(BSER_OBJECT);
        self.put_i64(len as i64);
        Ok(Compound { ser: self })
    }

    #[inline]
    fn serialize_struct_variant(
        self,
        name: &'static str,
        variant_index: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Self::SerializeStructVariant> {
        // This is e.g. E { N { foo: A, bar: B } }, where N is the
        // variant. Serialize this as { variant: { foo: valA, bar: valB } }.
        // That's really the same as serialize_tuple_variant.
        self.serialize_tuple_variant(name, variant_index, variant, len)
    }
}

#[doc(hidden)]
pub struct Compound<'a, W> {
    ser: &'a mut Serializer<W>,
}

macro_rules! impl_compound {
    ($trait:ty, [$($fns:ident),*]) => {
        impl<'a, W> $trait for Compound<'a, W>
            where W: io::Write
        {
            type Ok = ();
            type Error = Error;

            $(
                #[inline]
                fn $fns<T>(&mut self, value: &T) -> Result<()>
                    where T: ?Sized + ser::Serialize
                {
                    value.serialize(&mut *self.ser)
                }
            )*

            #[inline]
            fn end(self) -> Result<()> {
                Ok(())
            }
        }
    }
}

impl_compound!(ser::SerializeSeq, [serialize_element]);
impl_compound!(ser::SerializeTuple, [serialize_element]);
impl_compound!(ser::SerializeTupleStruct, [serialize_field]);
impl_compound!(ser::SerializeTupleVariant, [serialize_field]);
impl_compound!(ser::SerializeMap, [serialize_key, serialize_value]);

macro_rules! impl_compound_struct {
    ($trait:ty) => {
        impl<'a, W> $trait for Compound<'a, W>
        where
            W: io::Write,
        {
            type Ok = ();
            type Error = Error;

            #[inline]
            fn serialize_field<T>(&mut self, key: &'static str, value: &T) -> Result<()>
            where
                T: ?Sized + ser::Serialize,
            {
                // TODO: this can go wrong if writing out the key succeeds but
                // writing the value fails.
                ser::SerializeMap::serialize_key(self, key)?;
                ser::SerializeMap::serialize_value(self, value)
            }

            #[inline]
            fn end(self) -> Result<()> {
                ser::SerializeMap::end(self)
            }
        }
    };
}

impl_compound_struct!(ser::SerializeStruct);
impl_compound_struct!(ser::SerializeStructVariant);
</file>

<file path="crates/serde_bser/src/errors.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::fmt;

use serde::de;
use serde::ser;
use thiserror::Error;

use crate::header::header_byte_desc;

pub type Result<T> = ::std::result::Result<T, Error>;

#[derive(Error, Debug)]
pub enum Error {
    #[error("while deserializing BSER: invalid start byte for {}: {}", .kind, header_byte_desc(*.byte))]
    DeInvalidStartByte { kind: String, byte: u8 },

    #[error("error while deserializing BSER: {}", msg)]
    DeCustom { msg: String },

    #[error("while deserializing BSER: recursion limit exceeded with {}", .kind)]
    DeRecursionLimitExceeded { kind: String },

    #[error("Expected {} bytes read, but only read {} bytes", .expected, .read)]
    DeEof { expected: usize, read: usize },

    #[error("Invalid magic header: {:?}", .magic)]
    DeInvalidMagic { magic: Vec<u8> },

    #[error("reader error while deserializing")]
    DeReader {
        #[source]
        source: anyhow::Error,
    },

    #[error("error while serializing BSER: {}", .msg)]
    SerCustom { msg: String },

    #[error("while serializing BSER: need size of {}", .kind)]
    SerNeedSize { kind: &'static str },

    #[error("while serializing BSER: integer too big: {}", .v)]
    SerU64TooBig { v: u64 },

    #[error("IO Error")]
    Io(#[from] ::std::io::Error),
}

impl Error {
    pub fn de_reader_error(source: anyhow::Error) -> Self {
        Self::DeReader { source }
    }
}

impl de::Error for Error {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        Error::DeCustom {
            msg: format!("{}", msg),
        }
    }
}

impl ser::Error for Error {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        Error::SerCustom {
            msg: format!("{}", msg),
        }
    }
}
</file>

<file path="crates/serde_bser/src/header.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Header constants for BSER.

pub const BSER_MAGIC: u8 = 0x00;
pub const BSER_VERSION_1: u8 = 0x01;
pub const BSER_VERSION_2: u8 = 0x02;
pub const BSER_V1_HEADER: &[u8] = &[BSER_MAGIC, BSER_VERSION_1, BSER_INT32];
pub const BSER_V2_HEADER: &[u8] = &[BSER_MAGIC, BSER_VERSION_2, 0x00, 0x00, 0x00, 0x00];
pub const EMPTY_HEADER: &[u8] = b"\x00\x02\x00\x00\x00\x00\x05\x00\x00\x00\x00";

pub const BSER_ARRAY: u8 = 0x00;
pub const BSER_OBJECT: u8 = 0x01;
pub const BSER_BYTESTRING: u8 = 0x02;
pub const BSER_INT8: u8 = 0x03;
pub const BSER_INT16: u8 = 0x04;
pub const BSER_INT32: u8 = 0x05;
pub const BSER_INT64: u8 = 0x06;
pub const BSER_REAL: u8 = 0x07;
pub const BSER_TRUE: u8 = 0x08;
pub const BSER_FALSE: u8 = 0x09;
pub const BSER_NULL: u8 = 0x0a;
pub const BSER_TEMPLATE: u8 = 0x0b;
pub const BSER_SKIP: u8 = 0x0c;
pub const BSER_UTF8STRING: u8 = 0x0d;

// Capabilities (we would ideally want to use EnumSet here, but
// https://github.com/contain-rs/enum-set/issues/21 stops us)
#[allow(unused)]
pub const BSER_CAP_DISABLE_UNICODE: u8 = 0x01;
#[allow(unused)]
pub const BSER_CAP_DISABLE_UNICODE_FOR_ERRORS: u8 = 0x02;

pub fn header_byte_desc(byte: u8) -> String {
    match byte {
        BSER_ARRAY => "BSER_ARRAY".into(),
        BSER_OBJECT => "BSER_OBJECT".into(),
        BSER_BYTESTRING => "BSER_BYTESTRING".into(),
        BSER_INT8 => "BSER_INT8".into(),
        BSER_INT16 => "BSER_INT16".into(),
        BSER_INT32 => "BSER_INT32".into(),
        BSER_INT64 => "BSER_INT64".into(),
        BSER_REAL => "BSER_REAL".into(),
        BSER_TRUE => "BSER_TRUE".into(),
        BSER_FALSE => "BSER_FALSE".into(),
        BSER_NULL => "BSER_NULL".into(),
        BSER_TEMPLATE => "BSER_TEMPLATE".into(),
        BSER_SKIP => "BSER_SKIP".into(),
        BSER_UTF8STRING => "BSER_UTF8STRING".into(),
        ch => format!("unknown byte '{:?}'", ch),
    }
}
</file>

<file path="crates/watchman/src/scm/mercurial.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::path::Path;

use super::{
    command_output, command_output_bytes_with_env, command_output_with_env, output_lines,
    output_nul_paths,
};

pub fn merge_base(
    repo_root: &Path,
    mergebase_with: &str,
    request_id: Option<&str>,
) -> Result<String, String> {
    command_output_with_env(
        repo_root,
        "hg",
        &[
            "log",
            "-r",
            &format!("ancestor(., {})", quote_revset_string(mergebase_with)),
            "-T",
            "{node}",
        ],
        request_id.map(|request_id| ("HGREQUESTID", request_id)),
    )
}

pub fn changed_files(
    repo_root: &Path,
    mergebase: &str,
    request_id: Option<&str>,
) -> Result<Vec<String>, String> {
    Ok(output_nul_paths(command_output_bytes_with_env(
        repo_root,
        "hg",
        &[
            "status",
            "-n",
            "-0",
            "--rev",
            mergebase,
            "--modified",
            "--added",
            "--removed",
            "--deleted",
        ],
        request_id.map(|request_id| ("HGREQUESTID", request_id)),
    )?)
    .into_iter()
    .collect())
}

fn quote_revset_string(value: &str) -> String {
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

pub fn commits_prior_to_and_including(
    repo_root: &Path,
    commit: &str,
    max_commits: usize,
) -> Result<Vec<String>, String> {
    let limit = max_commits.to_string();
    Ok(output_lines(command_output(
        repo_root,
        "hg",
        &[
            "log",
            "-r",
            &format!("ancestors({})", quote_revset_string(commit)),
            "-l",
            &limit,
            "-T",
            "{node}\n",
        ],
    )?))
}
</file>

<file path="crates/watchman/src/persistence.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::root::RootRegistry;
use crate::trigger::TriggerRegistry;

const CURRENT_STATE_VERSION: &str = "0.1";

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RestoreReport {
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct PersistedState {
    pub version: String,
    pub watched: Vec<PersistedRoot>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Eq, PartialEq)]
pub struct PersistedRoot {
    pub path: PathBuf,
    #[serde(default)]
    pub triggers: Vec<Value>,
}

pub fn snapshot(roots: &RootRegistry, triggers: &TriggerRegistry) -> PersistedState {
    let watched = roots
        .list_roots()
        .into_iter()
        .map(|path| PersistedRoot {
            triggers: triggers.list(&path),
            path,
        })
        .collect();
    PersistedState {
        version: CURRENT_STATE_VERSION.to_string(),
        watched,
    }
}

pub fn save_statefile(
    statefile: &Path,
    roots: &RootRegistry,
    triggers: &TriggerRegistry,
) -> io::Result<()> {
    let doc = snapshot(roots, triggers);
    let data = serde_json::to_vec_pretty(&doc)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    if let Some(parent) = statefile.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = temporary_path(statefile);
    fs::write(&tmp, data)?;
    fs::rename(&tmp, statefile)?;
    Ok(())
}

pub fn restore_statefile(
    statefile: &Path,
    roots: &mut RootRegistry,
    triggers: &mut TriggerRegistry,
) -> io::Result<RestoreReport> {
    let mut report = RestoreReport::default();
    let data = match fs::read(statefile) {
        Ok(data) => data,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(report),
        Err(err) => {
            report.warnings.push(format!(
                "failed to read statefile {}: {}",
                statefile.display(),
                err
            ));
            return Ok(report);
        }
    };
    let doc: PersistedState = match serde_json::from_slice(&data) {
        Ok(doc) => doc,
        Err(err) => {
            report.warnings.push(format!(
                "failed to parse statefile {}: {}",
                statefile.display(),
                err
            ));
            return Ok(report);
        }
    };

    if doc.version != CURRENT_STATE_VERSION {
        report.warnings.push(format!(
            "unsupported statefile version '{}' in {} (expected '{}')",
            doc.version,
            statefile.display(),
            CURRENT_STATE_VERSION,
        ));
        return Ok(report);
    }

    for root in doc.watched {
        let restored = match roots.watch_path(&root.path) {
            Ok(root_ref) => root_ref,
            Err(err) => {
                report.warnings.push(format!(
                    "failed to restore watched root {}: {}",
                    root.path.display(),
                    err
                ));
                continue;
            }
        };
        if let Err(err) = restored.prepare_for_use() {
            report.warnings.push(format!(
                "failed to prepare restored watch root {}: {}",
                restored.canonical_path().display(),
                err
            ));
            continue;
        }

        for trigger in root.triggers {
            if let Err(err) = triggers.register(
                restored.canonical_path(),
                trigger,
                restored.current_clock_string(),
            ) {
                report.warnings.push(format!(
                    "failed to restore trigger for {}: {}",
                    restored.canonical_path().display(),
                    err
                ));
            }
        }
    }

    Ok(report)
}

fn temporary_path(statefile: &Path) -> PathBuf {
    let file_name = statefile
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("state");
    statefile.with_file_name(format!("{}.tmp", file_name))
}
</file>

<file path="crates/watchman/src/poison.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

static POISONED_REASON: OnceLock<Mutex<Option<String>>> = OnceLock::new();

fn poison_slot() -> &'static Mutex<Option<String>> {
    POISONED_REASON.get_or_init(|| Mutex::new(None))
}

pub fn set_poison_state(dir: &str, now: SystemTime, syscall: &str, err: &io::Error) {
    let mut slot = poison_slot().lock().expect("poison lock poisoned");
    if slot.is_some() {
        return;
    }
    let timestamp = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let message = format!(
        "A non-recoverable condition has triggered.  Watchman needs your help!\n\
The triggering condition was at timestamp={}: {}({}) -> {}\n\
All requests will continue to fail with this message until you resolve\n\
the underlying problem.  You will find more information on fixing this at\n\
{}#poison-{}\n",
        timestamp,
        syscall,
        dir,
        err,
        trouble_url(),
        syscall
    );
    eprintln!("{message}");
    *slot = Some(message);
}

pub fn poisoned_reason() -> Option<String> {
    poison_slot().lock().expect("poison lock poisoned").clone()
}

pub fn clear_poison_state_for_test() {
    *poison_slot().lock().expect("poison lock poisoned") = None;
}

fn trouble_url() -> String {
    std::env::var("WATCHMAN_TROUBLE_URL").unwrap_or_else(|_| {
        "https://facebook.github.io/watchman/docs/troubleshooting.html".to_string()
    })
}
</file>

<file path="crates/watchman/src/watcher_fsevents.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc;

use notify::event::{CreateKind, ModifyKind, RemoveKind, RenameMode};
use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use crate::watcher::{FileChange, FileChangeKind, WatcherBackendRuntime, WatcherOutcome};

pub fn start_fsevents_backend(root_path: &Path) -> io::Result<WatcherBackendRuntime> {
    let (tx, rx) = mpsc::channel();
    let mut watcher = RecommendedWatcher::new(
        move |result| {
            let _ = tx.send(result);
        },
        Config::default(),
    )
    .map_err(|err| io::Error::other(format!("failed to create fsevents watcher: {err}")))?;

    watcher
        .watch(root_path, RecursiveMode::Recursive)
        .map_err(|err| io::Error::other(format!("failed to watch root with fsevents: {err}")))?;

    Ok(WatcherBackendRuntime::new_fsevents(watcher, rx))
}

pub fn translate_fsevents_notify_event(
    root_path: &Path,
    event: Event,
) -> io::Result<WatcherOutcome> {
    if event.need_rescan() {
        return Ok(WatcherOutcome::DesyncedRecrawl {
            reason: "FSEvents dropped stream".to_string(),
        });
    }

    let mut changes = Vec::new();
    match event.kind {
        EventKind::Create(CreateKind::Any | CreateKind::File | CreateKind::Folder) => {
            for path in event.paths {
                if let Some(path) = normalize_if_under_root(root_path, path) {
                    let path = current_filesystem_path(root_path, path);
                    changes.push(FileChange {
                        path,
                        kind: FileChangeKind::Create,
                    });
                }
            }
        }
        EventKind::Modify(ModifyKind::Name(mode)) => match mode {
            RenameMode::Both => {
                if let Some(from) = event
                    .paths
                    .first()
                    .cloned()
                    .and_then(|p| normalize_if_under_root(root_path, p))
                {
                    changes.push(FileChange {
                        path: from,
                        kind: FileChangeKind::Delete,
                    });
                }
                if let Some(to) = event
                    .paths
                    .get(1)
                    .cloned()
                    .and_then(|p| normalize_if_under_root(root_path, p))
                {
                    let to = current_filesystem_path(root_path, to);
                    changes.push(FileChange {
                        path: to,
                        kind: FileChangeKind::Create,
                    });
                }
            }
            RenameMode::From => {
                if let Some(from) = event
                    .paths
                    .first()
                    .cloned()
                    .and_then(|p| normalize_if_under_root(root_path, p))
                {
                    changes.push(FileChange {
                        path: from,
                        kind: FileChangeKind::Delete,
                    });
                }
            }
            RenameMode::To => {
                if let Some(to) = event
                    .paths
                    .first()
                    .cloned()
                    .and_then(|p| normalize_if_under_root(root_path, p))
                {
                    let to = current_filesystem_path(root_path, to);
                    changes.push(FileChange {
                        path: to,
                        kind: FileChangeKind::Create,
                    });
                }
            }
            _ => {}
        },
        EventKind::Modify(_) => {
            for path in event.paths {
                if let Some(path) = normalize_if_under_root(root_path, path) {
                    let exists = path_exists_for_fsevents(&path);
                    let path = if exists {
                        current_filesystem_path(root_path, path)
                    } else {
                        path
                    };
                    let kind = if exists {
                        FileChangeKind::Modify
                    } else {
                        FileChangeKind::Delete
                    };
                    if !exists {
                        push_nearest_existing_ancestor(root_path, &path, &mut changes);
                    }
                    changes.push(FileChange { path, kind });
                }
            }
        }
        EventKind::Remove(RemoveKind::Any | RemoveKind::File | RemoveKind::Folder) => {
            for path in event.paths {
                if let Some(path) = normalize_if_under_root(root_path, path) {
                    push_nearest_existing_ancestor(root_path, &path, &mut changes);
                    changes.push(FileChange {
                        path,
                        kind: FileChangeKind::Delete,
                    });
                }
            }
        }
        _ => {}
    }

    Ok(WatcherOutcome::ApplyEvents(changes))
}

fn path_exists_for_fsevents(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

fn current_filesystem_path(root_path: &Path, path: PathBuf) -> PathBuf {
    actual_case_path(root_path, &path).unwrap_or(path)
}

fn push_nearest_existing_ancestor(root_path: &Path, path: &Path, changes: &mut Vec<FileChange>) {
    let mut ancestor = path.parent();
    while let Some(candidate) = ancestor {
        if candidate == root_path {
            return;
        }
        if candidate.symlink_metadata().is_ok() {
            changes.push(FileChange {
                path: current_filesystem_path(root_path, candidate.to_path_buf()),
                kind: FileChangeKind::Modify,
            });
            return;
        }
        ancestor = candidate.parent();
    }
}

fn actual_case_path(root_path: &Path, path: &Path) -> Option<PathBuf> {
    let relative = normalize_if_under_root(root_path, path.to_path_buf())?
        .strip_prefix(root_path)
        .ok()?
        .to_path_buf();
    let mut actual = root_path.to_path_buf();
    for component in relative.components() {
        let Component::Normal(wanted) = component else {
            return None;
        };
        let wanted_text = wanted.to_string_lossy();
        let mut matched = None;
        for entry in actual.read_dir().ok()? {
            let entry = entry.ok()?;
            let name = entry.file_name();
            if name.to_string_lossy().eq_ignore_ascii_case(&wanted_text) {
                matched = Some(name);
                break;
            }
        }
        actual.push(matched?);
    }
    Some(actual)
}

fn normalize_if_under_root(root_path: &Path, path: PathBuf) -> Option<PathBuf> {
    let normalized_root = normalize_path(preferred_macos_path_alias(root_path))?;
    let normalized_path = normalize_path(preferred_macos_path_alias(&path))?;
    let relative = normalized_path.strip_prefix(&normalized_root).ok()?;
    Some(root_path.join(relative))
}

fn normalize_path(path: PathBuf) -> Option<PathBuf> {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::Normal(part) => normalized.push(part),
            Component::ParentDir => {
                if !normalized.pop() {
                    return None;
                }
            }
        }
    }
    Some(normalized)
}

#[cfg(target_os = "macos")]
fn preferred_macos_path_alias(path: &Path) -> PathBuf {
    let original_text = path.to_string_lossy();
    if original_text.starts_with("/var/") {
        return PathBuf::from(original_text.replacen("/var/", "/private/var/", 1));
    }
    path.to_path_buf()
}

#[cfg(not(target_os = "macos"))]
fn preferred_macos_path_alias(path: &Path) -> PathBuf {
    path.to_path_buf()
}
</file>

<file path="crates/watchman/src/watcher.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::sync::mpsc::TryRecvError;

use notify::{Error as NotifyError, Event as NotifyEvent, RecommendedWatcher};

use crate::watcher_fsevents::start_fsevents_backend;
use crate::watcher_fsevents::translate_fsevents_notify_event;
use crate::watcher_linux::start_linux_backend;
use crate::watcher_linux::translate_notify_event;

const SUPPORTED_WATCHERS: &[&str] = &["inotify", "fsevents"];
const KNOWN_UNIMPLEMENTED_WATCHERS: &[&str] = &["eden", "kqueue", "win32"];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WatcherNameStatus {
    Supported,
    PlatformIncompatible,
    KnownButUnimplemented,
    Unknown,
}

pub fn classify_watcher_name(watcher: &str) -> WatcherNameStatus {
    if is_watcher_supported_on_host(watcher) {
        WatcherNameStatus::Supported
    } else if SUPPORTED_WATCHERS.contains(&watcher) {
        WatcherNameStatus::PlatformIncompatible
    } else if KNOWN_UNIMPLEMENTED_WATCHERS.contains(&watcher) {
        WatcherNameStatus::KnownButUnimplemented
    } else {
        WatcherNameStatus::Unknown
    }
}

fn is_watcher_supported_on_host(watcher: &str) -> bool {
    #[cfg(target_os = "macos")]
    {
        watcher == "fsevents"
    }

    #[cfg(not(target_os = "macos"))]
    {
        watcher == "inotify"
    }
}

pub fn validate_supported_watcher(watcher: &str) -> io::Result<()> {
    match classify_watcher_name(watcher) {
        WatcherNameStatus::Supported => Ok(()),
        WatcherNameStatus::PlatformIncompatible => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("unsupported watcher backend on this platform: {watcher}"),
        )),
        WatcherNameStatus::KnownButUnimplemented => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("unsupported watcher backend: {watcher}"),
        )),
        WatcherNameStatus::Unknown => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unknown watcher backend: {watcher}"),
        )),
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FileChangeKind {
    Create,
    Delete,
    Modify,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileChange {
    pub path: PathBuf,
    pub kind: FileChangeKind,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WatcherOutcome {
    ApplyEvents(Vec<FileChange>),
    DesyncedRecrawl { reason: String },
    CancelRoot,
}

#[derive(Debug)]
pub enum WatcherBackendRuntime {
    Inotify {
        watcher: RecommendedWatcher,
        receiver: Receiver<Result<NotifyEvent, NotifyError>>,
    },
    Fsevents {
        watcher: RecommendedWatcher,
        receiver: Receiver<Result<NotifyEvent, NotifyError>>,
    },
}

impl WatcherBackendRuntime {
    pub fn new_inotify(
        watcher: RecommendedWatcher,
        receiver: Receiver<Result<NotifyEvent, NotifyError>>,
    ) -> Self {
        Self::Inotify { watcher, receiver }
    }

    pub fn new_fsevents(
        watcher: RecommendedWatcher,
        receiver: Receiver<Result<NotifyEvent, NotifyError>>,
    ) -> Self {
        Self::Fsevents { watcher, receiver }
    }

    pub fn watcher_name(&self) -> &'static str {
        match self {
            Self::Inotify { .. } => "inotify",
            Self::Fsevents { .. } => "fsevents",
        }
    }

    pub fn is_retained(&self) -> bool {
        match self {
            Self::Inotify { watcher, receiver } | Self::Fsevents { watcher, receiver } => {
                let _ = watcher;
                let _ = receiver;
                true
            }
        }
    }

    pub fn drain_outcomes(&self, root_path: &Path) -> io::Result<Vec<WatcherOutcome>> {
        let mut outcomes = Vec::new();
        let receiver = match self {
            Self::Inotify { receiver, .. } | Self::Fsevents { receiver, .. } => receiver,
        };

        loop {
            match receiver.try_recv() {
                Ok(Ok(event)) => match self {
                    Self::Inotify { .. } => {
                        outcomes.push(translate_notify_event(root_path, event)?)
                    }
                    Self::Fsevents { .. } => {
                        outcomes.push(translate_fsevents_notify_event(root_path, event)?)
                    }
                },
                Ok(Err(err)) => {
                    outcomes.push(WatcherOutcome::DesyncedRecrawl {
                        reason: format!("notify error: {err}"),
                    });
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    outcomes.push(WatcherOutcome::DesyncedRecrawl {
                        reason: "notify channel disconnected".to_string(),
                    });
                    break;
                }
            }
        }
        Ok(outcomes)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LinuxWatcherEvent {
    QueueOverflow,
    RootInvalidated { path: PathBuf },
    FileEvent(FileChange),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FseventsEvent {
    Dropped,
    UserDropped,
    KernelDropped,
    EventIdsWrapped,
    RootChanged,
    RootInvalidated,
    FileEvent(FileChange),
}

pub fn attach_watcher_backend(
    watcher: &str,
    root_path: &Path,
) -> io::Result<WatcherBackendRuntime> {
    validate_supported_watcher(watcher)?;

    match watcher {
        "inotify" => start_linux_backend(root_path),
        "fsevents" => start_fsevents_backend(root_path),
        other => unreachable!("validated watcher backend must be dispatchable: {other}"),
    }
}

pub fn classify_linux_event(root_path: &Path, event: LinuxWatcherEvent) -> WatcherOutcome {
    match event {
        LinuxWatcherEvent::QueueOverflow => WatcherOutcome::DesyncedRecrawl {
            reason: "IN_Q_OVERFLOW".to_string(),
        },
        LinuxWatcherEvent::RootInvalidated { path } => {
            if path == root_path {
                WatcherOutcome::CancelRoot
            } else {
                WatcherOutcome::ApplyEvents(vec![])
            }
        }
        LinuxWatcherEvent::FileEvent(change) => WatcherOutcome::ApplyEvents(vec![change]),
    }
}

pub fn classify_fsevents_event(_root_path: &Path, event: FseventsEvent) -> WatcherOutcome {
    match event {
        FseventsEvent::Dropped | FseventsEvent::UserDropped => WatcherOutcome::DesyncedRecrawl {
            reason: "UserDropped".to_string(),
        },
        FseventsEvent::KernelDropped => WatcherOutcome::DesyncedRecrawl {
            reason: "KernelDropped".to_string(),
        },
        FseventsEvent::EventIdsWrapped => WatcherOutcome::ApplyEvents(vec![]),
        FseventsEvent::RootChanged => WatcherOutcome::CancelRoot,
        FseventsEvent::RootInvalidated => WatcherOutcome::ApplyEvents(vec![]),
        FseventsEvent::FileEvent(change) => WatcherOutcome::ApplyEvents(vec![change]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_contracts_dispatches_supported_backends_to_runtime_handles() {
        let root = std::env::temp_dir().join("watchman-backend-contracts-dispatch");
        std::fs::create_dir_all(&root).unwrap();

        let backend = attach_watcher_backend(host_supported_watcher(), &root).unwrap();
        assert_eq!(backend.watcher_name(), host_supported_watcher());
        assert!(backend.is_retained());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn backend_contracts_rejects_unsupported_backends_with_unsupported_error() {
        let root = std::env::temp_dir();
        let err = attach_watcher_backend("kqueue", &root).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        assert_eq!(err.to_string(), "unsupported watcher backend: kqueue");
    }

    #[test]
    fn backend_contracts_rejects_platform_incompatible_backends_with_clear_error() {
        let root = std::env::temp_dir();
        let err = attach_watcher_backend(platform_incompatible_watcher(), &root).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        assert_eq!(
            err.to_string(),
            format!(
                "unsupported watcher backend on this platform: {}",
                platform_incompatible_watcher()
            )
        );
    }

    #[test]
    fn backend_contracts_classifies_known_and_unknown_watcher_names() {
        assert_eq!(
            classify_watcher_name("fsevents"),
            if cfg!(target_os = "macos") {
                WatcherNameStatus::Supported
            } else {
                WatcherNameStatus::PlatformIncompatible
            }
        );
        assert_eq!(
            classify_watcher_name("inotify"),
            if cfg!(target_os = "macos") {
                WatcherNameStatus::PlatformIncompatible
            } else {
                WatcherNameStatus::Supported
            }
        );
        assert_eq!(
            classify_watcher_name("kqueue"),
            WatcherNameStatus::KnownButUnimplemented
        );
        assert_eq!(
            classify_watcher_name("eden"),
            WatcherNameStatus::KnownButUnimplemented
        );
        assert_eq!(
            classify_watcher_name("win32"),
            WatcherNameStatus::KnownButUnimplemented
        );
        assert_eq!(classify_watcher_name("bogus"), WatcherNameStatus::Unknown);
    }

    fn host_supported_watcher() -> &'static str {
        #[cfg(target_os = "macos")]
        {
            "fsevents"
        }

        #[cfg(not(target_os = "macos"))]
        {
            "inotify"
        }
    }

    fn platform_incompatible_watcher() -> &'static str {
        #[cfg(target_os = "macos")]
        {
            "inotify"
        }

        #[cfg(not(target_os = "macos"))]
        {
            "fsevents"
        }
    }
}
</file>

<file path="crates/watchman-client/src/transport/mod.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Platform-native transports for the private client connection task.

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::NamedPipe;

use tokio::io::{AsyncRead, AsyncWrite};

use crate::{Endpoint, Error};

/// A stream usable by the Watchman client task.
///
/// This remains crate-private so the public client API is independent of the
/// platform-specific connection implementation.
pub(crate) trait ReadWriteStream: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T> ReadWriteStream for T where T: AsyncRead + AsyncWrite + Unpin + Send {}

/// Establish a stream for a platform-native Watchman endpoint.
pub(crate) async fn connect(endpoint: Endpoint) -> Result<Box<dyn ReadWriteStream>, Error> {
    #[cfg(unix)]
    let stream = match endpoint {
        Endpoint::UnixSocket(path) => unix::connect(path).await?,
    };

    #[cfg(windows)]
    let stream = match endpoint {
        Endpoint::NamedPipe(path) => windows::connect(path).await?,
    };

    Ok(Box::new(stream))
}
</file>

<file path="crates/watchman-client/src/transport/windows.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use core::ffi::c_void;
use std::io::Error as IoError;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::windows::named_pipe::NamedPipeClient;
use winapi::um::fileapi::{CreateFileW, OPEN_EXISTING};
use winapi::um::handleapi::INVALID_HANDLE_VALUE;
use winapi::um::winbase::FILE_FLAG_OVERLAPPED;
use winapi::um::winnt::{GENERIC_READ, GENERIC_WRITE};

use crate::Error;

/// An asynchronous connection to a Watchman Windows named pipe.
pub struct NamedPipe {
    io: NamedPipeClient,
}

impl NamedPipe {
    /// Connect to a Watchman server's named pipe.
    pub async fn connect(path: PathBuf) -> Result<Self, Error> {
        let win_path = path
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>();

        let handle = unsafe {
            // SAFETY: `win_path` is NUL-terminated and remains valid for this call.
            CreateFileW(
                win_path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                std::ptr::null_mut(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(Error::Connect {
                endpoint: path,
                source: Box::new(IoError::last_os_error()),
            });
        }

        let io = unsafe {
            // SAFETY: `CreateFileW` returned a fresh owned handle. This is the only wrapper
            // created for it, and `NamedPipeClient::from_raw_handle` takes ownership even when
            // registering with Tokio fails; its temporary value then closes the handle. The
            // handle must not be closed or wrapped again after this call.
            NamedPipeClient::from_raw_handle(handle as *mut c_void).map_err(|err| {
                Error::Connect {
                    endpoint: path,
                    source: Box::new(err),
                }
            })?
        };
        Ok(Self { io })
    }
}

impl AsyncRead for NamedPipe {
    fn poll_read(
        self: Pin<&mut Self>,
        ctx: &mut Context,
        buf: &mut ReadBuf,
    ) -> Poll<Result<(), IoError>> {
        AsyncRead::poll_read(Pin::new(&mut self.get_mut().io), ctx, buf)
    }
}

impl AsyncWrite for NamedPipe {
    fn poll_write(
        self: Pin<&mut Self>,
        ctx: &mut Context,
        buf: &[u8],
    ) -> Poll<Result<usize, IoError>> {
        AsyncWrite::poll_write(Pin::new(&mut self.get_mut().io), ctx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, ctx: &mut Context) -> Poll<Result<(), IoError>> {
        AsyncWrite::poll_flush(Pin::new(&mut self.get_mut().io), ctx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, ctx: &mut Context) -> Poll<Result<(), IoError>> {
        AsyncWrite::poll_shutdown(Pin::new(&mut self.get_mut().io), ctx)
    }
}

/// Connect to a Watchman Windows named pipe.
pub(super) async fn connect(path: PathBuf) -> Result<NamedPipe, Error> {
    NamedPipe::connect(path).await
}
</file>

<file path="crates/watchman-client/src/named_pipe.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Compatibility export for the Windows named-pipe client transport.

#![cfg(windows)]

pub use crate::transport::NamedPipe;
</file>

<file path="crates/watchman-client/src/pdu.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! This module defines the request and response PDU types used by the
//! watchman protocol.

use std::fmt;
use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;
use serde::Serializer;
use serde_bser::value::Value;

use crate::expr::Expr;

#[derive(Deserialize, Debug)]
pub struct GetVersionResponse {
    pub version: String,
    pub buildinfo: Option<String>,
}

#[derive(Deserialize, Debug)]
pub struct WatchListResponse {
    pub roots: Vec<PathBuf>,
}

/// The `get-sockname` command response
#[derive(Deserialize, Debug)]
pub struct GetSockNameResponse {
    pub version: String,
    pub unix_domain: Option<PathBuf>,
    pub sockname: Option<PathBuf>,
    pub error: Option<String>,
}

/// The `clock` command response
#[derive(Deserialize, Debug)]
pub struct ClockResponse {
    pub version: String,
    pub clock: ClockSpec,
}

/// The `clock` command request.
#[derive(Serialize, Debug)]
pub struct ClockRequest(pub &'static str, pub PathBuf, pub ClockRequestParams);

#[derive(Serialize, Debug)]
pub struct ClockRequestParams {
    #[serde(skip_serializing_if = "SyncTimeout::is_disabled", default)]
    pub sync_timeout: SyncTimeout,
}

/// The `get-config` command request
#[derive(Serialize, Debug)]
pub struct GetConfigRequest(pub &'static str, pub PathBuf);

/// An incomplete, but typed, representation of the Watchman config file,
/// which usually lives in /etc/watchman.json. Add new fields as they're
/// needed, and it might be worth someday exposing the serde_bser::Value
/// directly so callers can parse it however they want.
#[derive(Deserialize, Debug)]
pub struct WatchmanConfig {
    pub ignore_dirs: Option<Vec<PathBuf>>,
}

/// The `get-config` command response
#[derive(Deserialize, Debug)]
pub struct GetConfigResponse {
    pub version: String,
    pub config: WatchmanConfig,
}

/// Parameters used by `state-enter` and `state-leave` commands.
#[derive(Serialize, Debug)]
pub struct StateEnterLeaveParams<'a> {
    /// The name of the state being asserted
    pub name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
    #[serde(skip_serializing_if = "SyncTimeout::is_default")]
    pub sync_timeout: SyncTimeout,
}

/// The `state-enter` or `state-leave` request.
/// You should use `Client::state_enter` rather than directly constructing
/// this type.
#[derive(Serialize, Debug)]
pub struct StateEnterLeaveRequest<'a>(pub &'static str, pub PathBuf, pub StateEnterLeaveParams<'a>);

/// The `state-enter` response
#[derive(Deserialize, Debug)]
pub struct StateEnterLeaveResponse {
    /// The watchman server version
    pub version: String,
}

/// The `watch-project` command request.
/// You should use `Client::resolve_root` rather than directly
/// constructing this type.
#[derive(Serialize, Debug)]
pub struct WatchProjectRequest(pub &'static str, pub PathBuf);

/// The `watch-project` response
#[derive(Deserialize, Debug)]
pub struct WatchProjectResponse {
    /// The watchman server version
    pub version: String,
    /// The path relative to the root of the project; if not none,
    /// this must be passed to QueryRequestCommon::relative_root
    pub relative_path: Option<PathBuf>,
    /// The root of the watched project
    pub watch: PathBuf,
    /// The watcher that the server is using to monitor this path
    pub watcher: String,
}

/// When using the `path` generator, this specifies a path to be
/// examined.
/// <https://facebook.github.io/watchman/docs/file-query.html#path-generator>
#[derive(Serialize, Clone, Debug)]
#[serde(untagged)]
pub enum PathGeneratorElement {
    RecursivePath(PathBuf),
    ConstrainedDepth { path: PathBuf, depth: i64 },
}

/// The `query` request
#[derive(Serialize, Clone, Debug)]
pub struct QueryRequest(pub &'static str, pub PathBuf, pub QueryRequestCommon);

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Serialize, Clone, Debug)]
#[serde(into = "i64")]
pub struct SettleDurationMs(pub std::time::Duration);

impl From<std::time::Duration> for SettleDurationMs {
    fn from(duration: std::time::Duration) -> Self {
        Self(duration)
    }
}

impl From<SettleDurationMs> for i64 {
    fn from(val: SettleDurationMs) -> Self {
        val.0.as_millis() as i64
    }
}

#[derive(Serialize, Clone, Debug, Default)]
#[serde(into = "i64")]
pub enum SyncTimeout {
    /// Use the default cookie synchronization timeout
    #[default]
    Default,
    /// Disable the use of a sync cookie.
    /// This can save ~15ms of latency, but may result in
    /// results from an outdated view of the filesystem.
    /// It is safe to use after you have performed a synchronized
    /// query or clock call, so that you can guarantee that the
    /// server is at least as current as the time that you started
    /// your processing.
    DisableCookie,
    /// Specify a timeout for the sync cookie.  You should not
    /// need to override the default value in most cases.
    /// Note that the server has millisecond level granularity
    /// for the timeout.
    Duration(std::time::Duration),
}

impl SyncTimeout {
    fn is_default(&self) -> bool {
        matches!(self, Self::Default)
    }

    fn is_disabled(&self) -> bool {
        matches!(self, Self::DisableCookie)
    }
}

impl From<std::time::Duration> for SyncTimeout {
    fn from(duration: std::time::Duration) -> Self {
        let millis = duration.as_millis();
        if millis == 0 {
            Self::DisableCookie
        } else {
            Self::Duration(duration)
        }
    }
}

impl From<SyncTimeout> for i64 {
    fn from(val: SyncTimeout) -> Self {
        match val {
            SyncTimeout::Default => 60_000,
            SyncTimeout::DisableCookie => 0,
            SyncTimeout::Duration(d) => d.as_millis() as i64,
        }
    }
}

/// The query parameters.
#[derive(Serialize, Default, Clone, Debug)]
pub struct QueryRequestCommon {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub glob: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub glob_noescape: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub glob_includedotfiles: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<Vec<PathGeneratorElement>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suffix: Option<Vec<PathBuf>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<Clock>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relative_root: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expression: Option<Expr>,
    pub fields: Vec<&'static str>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub empty_on_fresh_instance: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub omit_changed_files: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub fail_if_no_saved_state: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub case_sensitive: bool,
    #[serde(skip_serializing_if = "SyncTimeout::is_default", default)]
    pub sync_timeout: SyncTimeout,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub settle_period: Option<SettleDurationMs>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub settle_timeout: Option<SettleDurationMs>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub dedup_results: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lock_timeout: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub always_include_directories: bool,
}

#[derive(Deserialize, Clone, Debug)]
pub struct QueryDebugInfo {
    pub cookie_files: Option<Vec<PathBuf>>,
}

/// Holds the result of a query.
#[derive(Deserialize, Clone, Debug)]
#[serde(bound(deserialize = "F: Deserialize<'de>"))]
pub struct QueryResult<F>
where
    F: std::fmt::Debug + Clone,
{
    pub version: String,
    #[serde(default)]
    pub is_fresh_instance: bool,
    #[serde(default)]
    pub files: Option<Vec<F>>,
    pub clock: Clock,
    #[serde(rename = "state-enter")]
    #[doc(hidden)]
    pub state_enter: Option<String>,
    #[serde(rename = "state-leave")]
    #[doc(hidden)]
    pub state_leave: Option<String>,
    #[serde(rename = "metadata")]
    pub state_metadata: Option<Value>,
    #[serde(rename = "saved-state-info")]
    pub saved_state_info: Option<Value>,
    pub debug: Option<QueryDebugInfo>,
}

#[derive(Serialize, Default, Clone, Debug)]
pub struct SubscribeRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<Clock>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relative_root: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expression: Option<Expr>,
    pub fields: Vec<&'static str>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub empty_on_fresh_instance: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub case_sensitive: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub defer_vcs: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub defer: Vec<&'static str>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub drop: Vec<&'static str>,
}

#[derive(Serialize, Clone, Debug)]
pub struct SubscribeCommand(
    pub &'static str,
    pub PathBuf,
    pub String,
    pub SubscribeRequest,
);

#[derive(Deserialize, Debug)]
pub struct SubscribeResponse {
    pub version: String,
    #[allow(unused)]
    subscribe: String,
    pub clock: Clock,
    #[serde(default, rename = "asserted-states")]
    pub asserted_states: Vec<String>,
    #[serde(rename = "saved-state-info")]
    pub saved_state_info: Option<Value>,
}

#[derive(Deserialize, Serialize, Default, Clone, Debug)]
pub struct TriggerRequest {
    pub name: String,
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub append_files: bool,
    #[serde(skip_serializing_if = "Option::is_none", skip_deserializing)]
    pub expression: Option<Expr>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "TriggerStdinConfig::serialize",
        skip_deserializing
    )]
    pub stdin: Option<TriggerStdinConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stdout: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stderr: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_files_stdin: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chdir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relative_root: Option<PathBuf>,
}

#[derive(Clone, Debug, Default)]
pub enum TriggerStdinConfig {
    #[default]
    DevNull,
    FieldNames(Vec<String>),
    NamePerLine,
}

impl TriggerStdinConfig {
    fn serialize<S>(this: &Option<Self>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match this {
            Some(Self::DevNull) => serializer.serialize_str("/dev/null"),
            Some(Self::FieldNames(names)) => serializer.collect_seq(names.iter()),
            Some(Self::NamePerLine) => serializer.serialize_str("NAME_PER_LINE"),
            None => serializer.serialize_none(),
        }
    }
}

#[derive(Serialize, Clone, Debug)]
pub struct TriggerCommand(pub &'static str, pub PathBuf, pub TriggerRequest);

#[derive(Deserialize, Debug)]
pub struct TriggerResponse {
    pub version: String,
    pub disposition: String,
    pub triggerid: String,
}

#[derive(Serialize, Clone, Debug)]
pub struct TriggerDelCommand(pub &'static str, pub PathBuf, pub String);

#[derive(Deserialize, Debug)]
pub struct TriggerDelResponse {
    pub version: String,
    pub deleted: bool,
    pub trigger: String,
}

#[derive(Serialize, Clone, Debug)]
pub struct TriggerListCommand(pub &'static str, pub PathBuf);

#[derive(Deserialize, Debug)]
pub struct TriggerListResponse {
    pub version: String,
    pub triggers: Vec<TriggerRequest>,
}

#[derive(Serialize, Debug)]
pub struct Unsubscribe(pub &'static str, pub PathBuf, pub String);

#[derive(Deserialize, Debug)]
pub struct UnsubscribeResponse {
    pub version: String,
    pub unsubscribe: String,
}

#[derive(Serialize, Debug)]
pub struct GetAssertedStatesRequest(pub &'static str, pub PathBuf);

#[derive(Deserialize, Debug)]
pub struct State {
    pub name: String,
    pub state: String,
}

#[derive(Deserialize, Debug)]
pub struct GetAssertedStatesResponse {
    pub version: String,
    pub root: String,
    pub states: Vec<State>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(untagged)]
pub enum Clock {
    Spec(ClockSpec),
    ScmAware(FatClockData),
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(untagged)]
pub enum ClockSpec {
    StringClock(String),
    UnixTimestamp(i64),
}

impl Default for ClockSpec {
    fn default() -> Self {
        Self::null()
    }
}

impl ClockSpec {
    pub fn null() -> Self {
        Self::StringClock("c:0:0".to_string())
    }

    pub fn named_cursor(cursor: &str) -> Self {
        Self::StringClock(format!("n:{}", cursor))
    }

    pub fn unix_timestamp(time_t: i64) -> Self {
        Self::UnixTimestamp(time_t)
    }
}

impl From<ClockSpec> for Value {
    fn from(val: ClockSpec) -> Self {
        match val {
            ClockSpec::StringClock(st) => Value::Utf8String(st),
            ClockSpec::UnixTimestamp(ts) => Value::Integer(ts),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct FatClockData {
    pub clock: ClockSpec,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scm: Option<ScmAwareClockData>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ScmAwareClockData {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mergebase: Option<String>,
    #[serde(rename = "mergebase-with")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mergebase_with: Option<String>,
    #[serde(rename = "saved-state")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved_state: Option<SavedStateClockData>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct SavedStateClockData {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage: Option<String>,
    #[serde(rename = "commit-id")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config: Option<Value>,
}

#[derive(Deserialize, Debug, Clone, PartialEq)]
#[serde(untagged)]
pub enum ContentSha1Hex {
    Hash(String),
    Error { error: String },
    None,
}

/// Encodes the file type field returned in query results and
/// specified in expression terms.
///
/// <https://facebook.github.io/watchman/docs/expr/type.html>
///
/// Use this in your query file struct like this:
///
/// ```
/// use serde::Deserialize;
/// use watchman_client::prelude::*;
/// #[derive(Deserialize, Debug, Clone)]
/// struct NameAndType {
///     name: std::path::PathBuf,
///     #[serde(rename = "type")]
///     file_type: FileType,
/// }
/// ```
#[derive(Serialize, Deserialize, Debug, Clone, Copy)]
#[serde(from = "String", into = "String")]
pub enum FileType {
    BlockSpecial,
    CharSpecial,
    Directory,
    Regular,
    Fifo,
    Symlink,
    Socket,
    SolarisDoor,
    Unknown,
}

impl fmt::Display for FileType {
    fn fmt(&self, f: &mut fmt::Formatter) -> Result<(), fmt::Error> {
        f.write_str(&String::from(*self))
    }
}

impl From<String> for FileType {
    fn from(s: String) -> Self {
        match s.as_ref() {
            "b" => Self::BlockSpecial,
            "c" => Self::CharSpecial,
            "d" => Self::Directory,
            "f" => Self::Regular,
            "p" => Self::Fifo,
            "l" => Self::Symlink,
            "s" => Self::Socket,
            "D" => Self::SolarisDoor,
            "?" => Self::Unknown,
            unknown => panic!("Watchman Server returned impossible file type {}", unknown),
        }
    }
}

impl From<FileType> for String {
    fn from(val: FileType) -> Self {
        match val {
            FileType::BlockSpecial => "b",
            FileType::CharSpecial => "c",
            FileType::Directory => "d",
            FileType::Regular => "f",
            FileType::Fifo => "p",
            FileType::Symlink => "l",
            FileType::Socket => "s",
            FileType::SolarisDoor => "D",
            FileType::Unknown => "?",
        }
        .to_string()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use serde_bser::value::Value;

    use super::*;
    fn convert_bser_value<T>(input: Value) -> T
    where
        T: serde::de::DeserializeOwned,
    {
        let binary = serde_bser::ser::serialize(Vec::new(), input).unwrap();
        serde_bser::from_slice(&binary).unwrap()
    }

    #[test]
    fn test_content_sha1hex_hash() {
        let value: ContentSha1Hex =
            convert_bser_value("e820c2c600a36f05ba905cf1bf32c4834e804e22".into());
        assert_eq!(
            value,
            ContentSha1Hex::Hash("e820c2c600a36f05ba905cf1bf32c4834e804e22".into())
        );
    }

    #[test]
    fn test_content_sha1hex_error() {
        let mut error_obj: HashMap<String, Value> = HashMap::new();
        error_obj.insert("error".to_string(), "out of cookies".into());

        let value: ContentSha1Hex = convert_bser_value(error_obj.into());
        assert_eq!(
            value,
            ContentSha1Hex::Error {
                error: "out of cookies".into()
            }
        );
    }

    #[test]
    fn test_content_sha1hex_none() {
        let value: ContentSha1Hex = convert_bser_value(Value::Null);
        assert_eq!(value, ContentSha1Hex::None);
    }
}
</file>

<file path=".scratch/production-readiness/spec.md">
# Small owner-only Linux and macOS launch

**Status:** ready-for-agent

## Problem

The daemon, Rust client, BSER codec, and `unison-fsmonitor` already provide the core product. A credible v0.1.0 launch still needs a repeatable green gate, an enforced single-user socket boundary, bounds on ordinary inputs and subscription delivery, safe support output, reproducible dependencies, and verification of release archives before their assets are published.

This is a small-project launch for trusted users running the daemon under their own account. It is not a production service platform, durable data store, or broad compatibility promise.

## Launch contract

- Publish Linux x86_64 and macOS x86_64/arm64 archives containing `watchman`, `unison-fsmonitor`, and the license. Windows remains build-and-test only.
- Support owner-only local Unix sockets. Group, other, and secondary-group access are rejected for this release.
- Cap each complete daemon request frame at an inclusive 16 MiB of wire data across JSON, BSER V1, and BSER V2. Oversized or invalid declarations are rejected before their bodies are allocated.
- Enforce the existing 64 KiB `unison-fsmonitor` V1 line limit while reading. Retain its 256-event overflow-to-rescan and 4,096-pending-path collapse.
- Bound daemon unilateral delivery to 256 pending envelopes per session. Overflow terminates only that slow session.
- Bound each Rust-client subscription to 256 pending data notifications plus a reserved terminal notification. Overflow ends that subscription with `SubscriptionData::Canceled` after accepted notifications are drained.
- Treat persisted protocol state as optional, disposable convenience state. Unreadable, corrupt, or unsupported state is skipped with a warning rather than preventing startup.
- Use `watchman diag` as the supported shareable diagnostic command. Non-Facebook `rage` does not collect raw local state and redirects users to `diag`.
- Commit `Cargo.lock`, use locked resolution in CI and releases, and fail CI on RustSec vulnerability advisories.
- Build release archives from the exact tag, generate checksums, and run the existing archive verifier before uploading assets or updating Homebrew.
- Support only the latest release. Keep stop, uninstall or downgrade, optional-state removal, and troubleshooting instructions short and executable.

## Acceptance

- A clean checkout passes build, formatting, Clippy, doctests, workspace tests, and real-Unison acceptance in native and Watchman modes on supported CI hosts.
- Exact-limit daemon frames work; oversized JSON and BSER frames fail without body allocation or daemon-wide disruption.
- An unterminated helper line cannot grow beyond its documented limit.
- Slow daemon sessions and client subscriptions reach their documented terminal outcomes without unbounded queues or disruption to healthy consumers.
- Default, explicit, and inherited Unix socket startup cannot grant write access outside the daemon owner.
- Corrupt or incompatible optional state produces a warning, restores nothing from that file, and does not prevent startup.
- Representative secrets, raw configuration, environment values, state files, logs, arguments, and identifying path prefixes do not appear in supported diagnostic output.
- Release automation proves that archive inspection, host-native binary smoke checks, and checksum generation finish before GitHub asset or Homebrew publication.
- A new user can follow the quick start on a supported host to start the daemon, exercise both helper backends, collect safe diagnostics, and remove the installation or optional state.

## Explicit deferrals

- Exact partial-read and blocked-write deadlines.
- A fixed connection limit, admission queue semantics, cleanup timing, and delegated-proxy permit accounting.
- Crash-durable state guarantees, backup files, collision policies, and transactional rollback of runtime mutations.
- A stable diagnostic schema, a metrics backend, resource-pressure dashboards, log-rotation machinery, alerts, or SLOs.
- Advisory severity/fixability policy, database freshness governance, unmaintained/yanked-crate policy, and migration from StructOpt to Clap.
- Formal release approvers, publication authorities, retained-evidence inventories, withdrawal workflows, and post-launch scale gates.
- Multi-user or remote operation, Windows artifacts, signing, SBOMs, provenance attestations, and full upstream C++ parity.
</file>

<file path="crates/serde_bser/src/ser/test.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::f64::consts;

use serde::Serialize;

use super::serialize;
use super::serialize_v1;

#[derive(Debug, Serialize)]
#[allow(clippy::enum_variant_names)]
enum TestEnum {
    TestUnit,
    TestNewtype(#[serde(with = "serde_bytes")] &'static [u8]),
    TestTuple(i8, u64),
    TestStruct { abc: (), def: char },
}

#[derive(Debug, Serialize)]
struct SerializeStruct {
    test_list: Vec<i32>,
    test_tuple: (String, Option<f64>),
    test_enum: TestEnum,
    test_enum_list: Vec<TestEnum>,
}

#[derive(Debug, Serialize)]
struct SerializeV1Fixture {
    name: String,
    values: Vec<i32>,
    enabled: bool,
}

const BASIC_SERIALIZED: &[u8] = b"\x00\x02\x00\x00\x00\x00\x04\xcb\x00\x01\x03\x04\r\x03\t\
                                  test_list\x00\x03\x05\x03\x03\x03\x04\x03*\x04\xdb\x03\x05\x00\
                                  \x00\x08\x00\r\x03\ntest_tuple\x00\x03\x02\r\x03\x03foo\x07\
                                  \x18-DT\xfb!\t@\r\x03\ttest_enum\r\x03\x08TestUnit\r\x03\x0e\
                                  test_enum_list\x00\x03\x03\x01\x03\x01\r\x03\x0bTestNewtype\
                                  \x02\x03\tBSER test\x01\x03\x01\r\x03\tTestTuple\x00\x03\x02\x03*\
                                  \x06\xff\xff\xff\xff\xff\xff\xff\x7f\x01\x03\x01\r\x03\n\
                                  TestStruct\x00\x03\x02\r\x03\x03abc\n\r\x03\x03\
                                  def\r\x03\x04\xf0\x9f\x92\xa9";

const BASIC_V1_SERIALIZED: &[u8] = b"\x00\x01\x053\x00\x00\x00\x01\x03\x03\r\x03\x04name\
                                     \r\x03\x08watchman\r\x03\x06values\x00\x03\x03\x03\x07\
                                     \x03*\x04\x00\x04\r\x03\x07enabled\x08";

#[test]
fn test_basic_serialize() {
    let to_serialize = SerializeStruct {
        test_list: vec![3, 4, 42, 987, 2 << 18],
        test_tuple: ("foo".into(), Some(consts::PI)),
        test_enum: TestEnum::TestUnit,
        test_enum_list: vec![
            TestEnum::TestNewtype(&b"BSER test"[..]),
            TestEnum::TestTuple(42, i64::MAX as u64),
            TestEnum::TestStruct {
                abc: (),
                def: '\u{1f4a9}',
            },
        ],
    };

    let out = Vec::new();
    let out = serialize(out, to_serialize).unwrap();
    assert_eq!(out, BASIC_SERIALIZED);
}

#[test]
fn test_basic_serialize_v1() {
    let to_serialize = SerializeV1Fixture {
        name: "watchman".into(),
        values: vec![7, 42, 1024],
        enabled: true,
    };

    let out = serialize_v1(Vec::new(), to_serialize).unwrap();

    assert_eq!(out, BASIC_V1_SERIALIZED);
    assert_eq!(out[1], 1);
    assert_eq!(out[2], 5);
    assert_eq!(i32::from_le_bytes(out[3..7].try_into().unwrap()), 51);
}
</file>

<file path="crates/serde_bser/src/lib.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg_attr(fbcode_build, deny(warnings, rust_2018_idioms))]

pub mod bytestring;
pub mod de;
mod errors;
mod header;
pub mod ser;
pub mod value;

pub use crate::de::from_reader;
pub use crate::de::from_slice;
pub use crate::errors::Error;
pub use crate::ser::serialize;
pub use crate::ser::serialize_v1;
</file>

<file path="crates/watchman/src/config.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::ffi::OsString;
use std::io;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};

use serde_json::{Map, Value};

pub const DEFAULT_ROOT_FILES: &[&str] = &[".watchmanconfig", ".hg", ".git", ".svn"];

#[derive(Clone, Debug, Eq, PartialEq)]
struct EnvSignature {
    watchman_config_file: Option<OsString>,
    home: Option<OsString>,
}

#[derive(Clone, Debug, Default)]
struct GlobalConfigState {
    signature: Option<EnvSignature>,
    config_file_path: Option<PathBuf>,
    config: Map<String, Value>,
}

#[derive(Clone, Debug)]
pub struct ComputedRootFiles {
    pub enforcing: bool,
    pub root_files: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Configuration {
    local: Option<Map<String, Value>>,
}

impl Configuration {
    pub fn global() -> io::Result<Self> {
        ensure_global_config_loaded()?;
        Ok(Self::default())
    }

    pub fn for_root(root: &Path) -> io::Result<Self> {
        ensure_global_config_loaded()?;
        Ok(Self {
            local: load_optional_config_object(&root.join(".watchmanconfig"), ".watchmanconfig")?,
        })
    }

    pub fn global_config_file_path(&self) -> io::Result<Option<PathBuf>> {
        ensure_global_config_loaded()?;
        Ok(global_state()
            .read()
            .expect("global config lock poisoned")
            .config_file_path
            .clone())
    }

    pub fn get(&self, name: &str) -> io::Result<Option<Value>> {
        ensure_global_config_loaded()?;
        if let Some(local) = self.local.as_ref().and_then(|local| local.get(name)) {
            return Ok(Some(local.clone()));
        }
        Ok(global_state()
            .read()
            .expect("global config lock poisoned")
            .config
            .get(name)
            .cloned())
    }

    pub fn has_local(&self, name: &str) -> bool {
        self.local
            .as_ref()
            .is_some_and(|local| local.contains_key(name))
    }

    pub fn has_global(&self, name: &str) -> io::Result<bool> {
        ensure_global_config_loaded()?;
        Ok(global_state()
            .read()
            .expect("global config lock poisoned")
            .config
            .contains_key(name))
    }

    pub fn local_object(&self) -> Option<Value> {
        self.local
            .as_ref()
            .map(|local| Value::Object(local.clone()))
    }

    pub fn get_string(&self, name: &str, default: &str) -> io::Result<String> {
        match self.get(name)? {
            Some(value) => value
                .as_str()
                .map(ToOwned::to_owned)
                .ok_or_else(|| type_error(name, "a string")),
            None => Ok(default.to_string()),
        }
    }

    pub fn get_int(&self, name: &str, default: i64) -> io::Result<i64> {
        match self.get(name)? {
            Some(value) => value.as_i64().ok_or_else(|| type_error(name, "an integer")),
            None => Ok(default),
        }
    }

    pub fn get_bool(&self, name: &str, default: bool) -> io::Result<bool> {
        match self.get(name)? {
            Some(value) => value.as_bool().ok_or_else(|| type_error(name, "a boolean")),
            None => Ok(default),
        }
    }

    pub fn get_object(&self, name: &str) -> io::Result<Option<Map<String, Value>>> {
        let Some(value) = self.get(name)? else {
            return Ok(None);
        };
        let Some(object) = value.as_object() else {
            return Err(type_error(name, "an object"));
        };
        Ok(Some(object.clone()))
    }

    pub fn get_double(&self, name: &str, default: f64) -> io::Result<f64> {
        match self.get(name)? {
            Some(value) => value.as_f64().ok_or_else(|| type_error(name, "a number")),
            None => Ok(default),
        }
    }

    pub fn get_string_array(&self, name: &str) -> io::Result<Option<Vec<String>>> {
        let Some(value) = self.get(name)? else {
            return Ok(None);
        };
        let Some(values) = value.as_array() else {
            return Err(type_error(name, "an array of strings"));
        };
        let mut result = Vec::with_capacity(values.len());
        for value in values {
            let Some(value) = value.as_str() else {
                return Err(type_error(name, "an array of strings"));
            };
            result.push(value.to_string());
        }
        Ok(Some(result))
    }

    pub fn compute_root_files(&self) -> io::Result<ComputedRootFiles> {
        let mut enforcing = self.get_bool("enforce_root_files", false)?;

        if let Some(mut root_files) = self.get_string_array("root_files")? {
            prepend_watchmanconfig(&mut root_files);
            return Ok(ComputedRootFiles {
                enforcing,
                root_files,
            });
        }

        if let Some(mut root_files) = self.get_string_array("root_restrict_files")? {
            prepend_watchmanconfig(&mut root_files);
            enforcing = true;
            return Ok(ComputedRootFiles {
                enforcing,
                root_files,
            });
        }

        Ok(ComputedRootFiles {
            enforcing,
            root_files: DEFAULT_ROOT_FILES
                .iter()
                .map(|name| (*name).to_string())
                .collect(),
        })
    }
}

pub fn reload_global_config() -> io::Result<()> {
    let signature = current_signature();
    let (config_file_path, config) = load_global_config_files()?;
    let mut state = global_state().write().expect("global config lock poisoned");
    state.signature = Some(signature);
    state.config_file_path = config_file_path;
    state.config = config;
    Ok(())
}

pub fn default_global_config_path() -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from("C:/ProgramData/facebook/watchman.json")
    }

    #[cfg(not(windows))]
    {
        PathBuf::from("/etc/watchman.json")
    }
}

fn ensure_global_config_loaded() -> io::Result<()> {
    let signature = current_signature();
    let reload_needed = {
        let state = global_state().read().expect("global config lock poisoned");
        state.signature.as_ref() != Some(&signature)
    };
    if reload_needed {
        reload_global_config()?;
    }
    Ok(())
}

fn global_state() -> &'static RwLock<GlobalConfigState> {
    static GLOBAL_CONFIG: OnceLock<RwLock<GlobalConfigState>> = OnceLock::new();
    GLOBAL_CONFIG.get_or_init(|| RwLock::new(GlobalConfigState::default()))
}

fn current_signature() -> EnvSignature {
    EnvSignature {
        watchman_config_file: std::env::var_os("WATCHMAN_CONFIG_FILE"),
        home: home_dir_env(),
    }
}

fn home_dir_env() -> Option<OsString> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
    }

    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
    }
}

fn load_global_config_files() -> io::Result<(Option<PathBuf>, Map<String, Value>)> {
    let (system_path, mut config) = load_system_config()?;
    if let Some(user_path) = user_config_path() {
        if let Some(user_config) =
            load_optional_config_object(&user_path, &user_path.display().to_string())?
        {
            for (key, value) in user_config {
                config.insert(key, value);
            }
        }
    }
    Ok((system_path, config))
}

fn load_system_config() -> io::Result<(Option<PathBuf>, Map<String, Value>)> {
    let config_path = std::env::var_os("WATCHMAN_CONFIG_FILE")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(default_global_config_path);

    match load_optional_config_object(&config_path, &config_path.display().to_string())? {
        Some(config) => Ok((Some(config_path), config)),
        None => {
            let fallback_path = PathBuf::from(format!("{}.default", config_path.display()));
            match load_optional_config_object(&fallback_path, &fallback_path.display().to_string())?
            {
                Some(config) => Ok((Some(fallback_path), config)),
                None => Ok((None, Map::new())),
            }
        }
    }
}

fn user_config_path() -> Option<PathBuf> {
    home_dir_env()
        .map(PathBuf::from)
        .map(|path| path.join(".watchman.json"))
}

fn load_optional_config_object(path: &Path, label: &str) -> io::Result<Option<Map<String, Value>>> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(io::Error::new(
                err.kind(),
                format!("failed to load {label}: {err}"),
            ));
        }
    };

    let parsed: Value = serde_json::from_str(&raw).map_err(|err| {
        io::Error::new(
            ErrorKind::InvalidData,
            format!("failed to parse json from {label}: {err}"),
        )
    })?;
    let Some(object) = parsed.as_object() else {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("config {label} must be a JSON object"),
        ));
    };
    Ok(Some(object.clone()))
}

fn prepend_watchmanconfig(root_files: &mut Vec<String>) {
    if root_files
        .first()
        .is_some_and(|name| name == ".watchmanconfig")
    {
        return;
    }

    root_files.retain(|name| name != ".watchmanconfig");
    root_files.insert(0, ".watchmanconfig".to_string());
}

fn type_error(name: &str, expected: &str) -> io::Error {
    io::Error::new(
        ErrorKind::InvalidData,
        format!("Expected config value {name} to be {expected}"),
    )
}

#[cfg(test)]
impl Configuration {
    pub(crate) fn from_local(local: Map<String, Value>) -> Self {
        Self { local: Some(local) }
    }
}
</file>

<file path="crates/watchman/src/debug_cmds.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use serde_json::json;

use crate::root::{RootRegistry, WatchedRoot};
use crate::session::ClientSession;
use crate::view::ExpensiveFieldCacheStats;
use crate::view::QueryableView;

fn cache_stats_fields(
    stats: ExpensiveFieldCacheStats,
    negative_cache_items: Option<usize>,
) -> serde_json::Value {
    json!({
        "cacheHit": stats.hits,
        "cacheShare": 0,
        "cacheMiss": stats.misses,
        "cacheEvict": stats.evictions,
        "cacheStore": 0,
        "cacheLoad": 0,
        "cacheErase": 0,
        "clearCount": 0,
        "size": stats.items,
        "items": stats.items,
        "maxItems": stats.max_items,
        "hits": stats.hits,
        "misses": stats.misses,
        "evictions": stats.evictions,
        "negativeCacheItems": negative_cache_items,
    })
}

pub fn cache_stats_response(root: &WatchedRoot, command: &str) -> serde_json::Value {
    let stats = match command {
        crate::protocol::COMMAND_DEBUG_CONTENTHASH => root.content_hash_cache_stats(),
        crate::protocol::COMMAND_DEBUG_SYMLINK_TARGET_CACHE => root.symlink_target_cache_stats(),
        _ => ExpensiveFieldCacheStats::default(),
    };

    let negative_cache_items = match command {
        crate::protocol::COMMAND_DEBUG_CONTENTHASH => None,
        crate::protocol::COMMAND_DEBUG_SYMLINK_TARGET_CACHE => None,
        _ => None,
    };

    let mut response = json!({
        "version": crate::PACKAGE_VERSION,
    });

    response
        .as_object_mut()
        .expect("cache stats response should be an object")
        .extend(
            cache_stats_fields(stats, negative_cache_items)
                .as_object()
                .expect("cache stats fields should be an object")
                .clone(),
        );

    response
}

pub fn root_status(root: &WatchedRoot) -> serde_json::Value {
    json!({
        "path": root.canonical_path(),
        "cancelled": root.is_canceled(),
        "canceled": root.is_canceled(),
        "fstype": root.filesystem_type(),
        "watcher": root.backend_name().unwrap_or_else(|| root.watcher().to_string()),
        "uptime": root.uptime_seconds(),
        "crawl_status": "idle",
        "done_initial": true,
        "warning": root.warning(),
        "failure_reason": root.failure_reason(),
        "recrawl_info": root.view().recrawl_info().map(|info| json!({
            "reason": info.reason,
            "at_tick": info.at_tick,
            "warning": info.warning,
        })),
    })
}

pub fn debug_status(roots: &RootRegistry, session: &ClientSession) -> serde_json::Value {
    json!({
        "version": crate::PACKAGE_VERSION,
        "roots": roots
            .active_roots()
            .into_iter()
            .map(|root| root_status(&root))
            .collect::<Vec<_>>(),
        "clients": [session.debug_status()],
    })
}

pub fn watcher_info(root: &WatchedRoot) -> serde_json::Value {
    json!({
        "version": crate::PACKAGE_VERSION,
        "watcher-debug-info": {
            "root": root.canonical_path(),
            "watcher": root.backend_name().unwrap_or_else(|| root.watcher().to_string()),
            "pending_changes": root.view().pending_changes().len(),
            "files": root.view().snapshot_files().len(),
        },
    })
}
</file>

<file path="crates/watchman/src/delegate.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::fs::OpenOptions;
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use serde_json::json;

use crate::root::RootRegistry;
use crate::trigger::TriggerRegistry;

#[derive(Clone, Debug)]
pub struct CppDelegate {
    binary: String,
    socket_path: PathBuf,
    statefile: PathBuf,
    pidfile: PathBuf,
    logfile: PathBuf,
    config_file: Option<PathBuf>,
}

impl CppDelegate {
    pub fn for_rust_daemon(
        unix_listener_path: &Path,
        statefile: Option<&Path>,
        pidfile: Option<&Path>,
        logfile: Option<&Path>,
    ) -> Self {
        Self {
            binary: std::env::var("WATCHMAN_CPP_BINARY")
                .or_else(|_| std::env::var("WATCHMAN_BINARY"))
                .unwrap_or_else(|_| "watchman".to_string()),
            socket_path: suffixed_path(unix_listener_path, "cpp"),
            statefile: suffixed_path(statefile.unwrap_or(unix_listener_path), "cpp-state"),
            pidfile: suffixed_path(pidfile.unwrap_or(unix_listener_path), "cpp-pid"),
            logfile: suffixed_path(logfile.unwrap_or(unix_listener_path), "cpp-log"),
            config_file: std::env::var_os("WATCHMAN_CONFIG_FILE").map(PathBuf::from),
        }
    }

    pub fn sync(&self, roots: &RootRegistry, triggers: &TriggerRegistry) -> io::Result<()> {
        let _ = self.request(&[json!("watch-del-all")])?;
        for root in roots.list_roots() {
            let _ = self.request(&[json!("watch-project"), json!(root)])?;
        }
        for (root, root_triggers) in triggers.snapshot() {
            for trigger in root_triggers {
                let _ = self.request(&[json!("trigger"), json!(root), trigger])?;
            }
        }
        Ok(())
    }

    pub fn request(&self, request: &[Value]) -> io::Result<Vec<Value>> {
        let mut stream = self.connect()?;
        crate::daemon::set_unix_stream_read_timeout(&stream, Some(Duration::from_millis(50)))
            .map_err(io::Error::other)?;
        let mut payload = serde_json::to_vec(request)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        payload.push(b'\n');
        stream.write_all(&payload)?;

        let mut buffer = Vec::new();
        let mut chunk = [0; 4096];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                Err(err)
                    if err.kind() == io::ErrorKind::WouldBlock
                        || err.kind() == io::ErrorKind::TimedOut =>
                {
                    if !buffer.is_empty() {
                        break;
                    }
                }
                Err(err) => return Err(err),
            }
        }

        let mut responses = Vec::new();
        for line in buffer.split(|byte| *byte == b'\n') {
            if line.is_empty() {
                continue;
            }
            let value = serde_json::from_slice(line)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
            responses.push(value);
        }
        Ok(responses)
    }

    pub fn connect(&self) -> io::Result<UnixStream> {
        self.ensure_running()?;
        UnixStream::connect(&self.socket_path)
    }

    fn ensure_running(&self) -> io::Result<()> {
        if UnixStream::connect(&self.socket_path).is_ok() {
            return Ok(());
        }

        self.spawn()?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if UnixStream::connect(&self.socket_path).is_ok() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "timed out waiting for delegated C++ daemon at {}",
                        self.socket_path.display()
                    ),
                ));
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn spawn(&self) -> io::Result<()> {
        if let Some(parent) = self.socket_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if let Some(parent) = self.statefile.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if let Some(parent) = self.pidfile.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if let Some(parent) = self.logfile.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let _ = std::fs::remove_file(&self.socket_path);

        let stdout = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.logfile)?;
        let stderr = stdout.try_clone()?;
        let mut command = Command::new(&self.binary);
        command
            .arg("--foreground")
            .arg(format!("--sockname={}", self.socket_path.display()))
            .arg(format!("--statefile={}", self.statefile.display()))
            .arg(format!("--pidfile={}", self.pidfile.display()))
            .arg(format!("--logfile={}", self.logfile.display()))
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr));
        command.env_remove("WATCHMAN_USE_RUST");
        command.env_remove("WATCHMAN_RUST_BINARY");
        if let Some(config_file) = self.config_file.as_ref() {
            command.env("WATCHMAN_CONFIG_FILE", config_file);
        }
        let _ = command.spawn()?;
        Ok(())
    }
}

fn suffixed_path(path: &Path, suffix: &str) -> PathBuf {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("watchman");
    path.with_file_name(format!("{}.{}", file_name, suffix))
}

#[cfg(test)]
mod tests {
    use super::CppDelegate;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    fn unique_temp_dir(name: &str) -> PathBuf {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "watchman-delegate-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn wait_for_file(path: &std::path::Path) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if path.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("timed out waiting for {}", path.display());
    }

    #[test]
    fn cpp_delegate_spawn_uses_cpp_sockname_flag() {
        let dir = unique_temp_dir("spawn-flags");
        let log_path = dir.join("captured-args.txt");
        let binary_path = dir.join("fake-watchman.sh");
        fs::write(
            &binary_path,
            format!(
                "#!/bin/sh\nprintf '%s\n' \"$@\" > \"{}\"\n",
                log_path.display()
            ),
        )
        .unwrap();
        let mut perms = fs::metadata(&binary_path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&binary_path, perms).unwrap();

        let delegate = CppDelegate {
            binary: binary_path.display().to_string(),
            socket_path: dir.join("sock"),
            statefile: dir.join("state"),
            pidfile: dir.join("pid"),
            logfile: dir.join("delegate.log"),
            config_file: None,
        };

        delegate.spawn().unwrap();
        wait_for_file(&log_path);

        let args = fs::read_to_string(&log_path).unwrap();
        assert!(args.contains("--foreground\n"), "unexpected args: {args}");
        assert!(
            args.contains(&format!("--sockname={}\n", delegate.socket_path.display())),
            "unexpected args: {args}"
        );
        assert!(
            !args.contains("--unix-listener-path="),
            "unexpected args: {args}"
        );
    }
}
</file>

<file path="crates/watchman/src/process_lock.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#[cfg(unix)]
use std::fs::OpenOptions;
#[cfg(unix)]
use std::io::{Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

#[cfg(unix)]
pub struct ProcessLock {
    lock_file: std::fs::File,
}

#[cfg(not(unix))]
pub struct ProcessLock;

#[cfg(unix)]
impl ProcessLock {
    pub fn try_acquire(pidfile: &Path) -> anyhow::Result<Self> {
        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(pidfile)?;

        let result = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if result != 0 {
            let mut owner = String::new();
            let mut file_for_read = lock_file;
            file_for_read.seek(SeekFrom::Start(0))?;
            let _ = file_for_read.read_to_string(&mut owner);
            let errno = std::io::Error::last_os_error();
            anyhow::bail!(
                "failed to lock pidfile {}: process {} owns it: {}, and my pid = {}",
                pidfile.display(),
                owner.trim(),
                errno,
                std::process::id()
            );
        }

        Ok(Self { lock_file })
    }

    pub fn write_pid(&self) -> anyhow::Result<()> {
        self.lock_file.set_len(0)?;
        (&self.lock_file).write_all(std::process::id().to_string().as_bytes())?;
        self.lock_file.sync_all()?;
        Ok(())
    }
}

#[cfg(not(unix))]
impl ProcessLock {
    pub fn try_acquire(_pidfile: &Path) -> anyhow::Result<Self> {
        anyhow::bail!("pidfile locks are not supported on this platform")
    }

    pub fn write_pid(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

pub fn read_pidfile(path: &PathBuf) -> anyhow::Result<String> {
    Ok(std::fs::read_to_string(path)?)
}
</file>

<file path="crates/watchman/src/saved_state.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::path::{Component, Path, PathBuf};

use serde_json::{Value, json};

pub struct SavedStateLookup {
    pub clock_saved_state: Value,
    pub info: Value,
    pub commit_id: Option<String>,
}

pub fn lookup_local_saved_state(
    watched_root: &Path,
    saved_state: &serde_json::Map<String, Value>,
    mergebase: &str,
) -> Result<SavedStateLookup, String> {
    let storage = saved_state
        .get("storage")
        .and_then(Value::as_str)
        .unwrap_or("local");
    if storage != "local" {
        return Err(format!("invalid storage type '{}'", storage));
    }

    let config = saved_state
        .get("config")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let config_object = config
        .as_object()
        .ok_or_else(|| "saved state config must be an object".to_string())?;
    let local_storage_path = config_object
        .get("local-storage-path")
        .ok_or_else(|| "'local-storage-path' must be present in saved state config".to_string())?
        .as_str()
        .ok_or_else(|| "'local-storage-path' must be a string".to_string())?;
    let local_storage_path = PathBuf::from(local_storage_path);
    if !local_storage_path.is_absolute() {
        return Err("'local-storage-path' must be an absolute path".to_string());
    }
    let project = config_object
        .get("project")
        .ok_or_else(|| "'project' must be present in saved state config".to_string())?
        .as_str()
        .ok_or_else(|| "'project' must be a string".to_string())?;
    if !is_safe_relative_path(Path::new(project)) {
        return Err("'project' must be a relative path".to_string());
    }
    let project_metadata = config_object
        .get("project-metadata")
        .map(|value| {
            value
                .as_str()
                .ok_or_else(|| "'project-metadata' must be a string".to_string())
        })
        .transpose()?;
    let max_commits = config_object
        .get("max-commits")
        .map(|value| {
            let commits = value
                .as_i64()
                .ok_or_else(|| "'max-commits' must be an integer".to_string())?;
            if commits <= 0 {
                return Err("'max-commits' must be a positive integer".to_string());
            }
            Ok(commits as usize)
        })
        .transpose()?
        .unwrap_or(10);

    let commits = crate::scm::commits_prior_to_and_including(watched_root, mergebase, max_commits)?;
    for commit in commits {
        let filename = match project_metadata {
            Some(metadata) => format!("{commit}_{metadata}"),
            None => commit.clone(),
        };
        let path = local_storage_path.join(project).join(filename);
        if path.exists() {
            return Ok(SavedStateLookup {
                clock_saved_state: json!({
                    "storage": storage,
                    "config": config,
                    "commit-id": commit,
                }),
                info: json!({"local-path": path, "commit-id": commit}),
                commit_id: Some(commit),
            });
        }
    }

    Ok(SavedStateLookup {
        clock_saved_state: json!({"storage": storage, "config": config}),
        info: json!({"error": "No suitable saved state found"}),
        commit_id: None,
    })
}

fn is_safe_relative_path(path: &Path) -> bool {
    !path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved_state_config(config: Value) -> serde_json::Map<String, Value> {
        serde_json::from_value(json!({
            "storage": "local",
            "config": config,
        }))
        .unwrap()
    }

    #[test]
    fn lookup_local_saved_state_rejects_non_object_config() {
        let err = match lookup_local_saved_state(
            Path::new("/tmp"),
            &saved_state_config(json!("bad")),
            "deadbeef",
        ) {
            Ok(_) => panic!("expected config error"),
            Err(err) => err,
        };
        assert_eq!(err, "saved state config must be an object");
    }

    #[test]
    fn lookup_local_saved_state_rejects_non_string_or_relative_path_fields() {
        let non_string_path = match lookup_local_saved_state(
            Path::new("/tmp"),
            &saved_state_config(json!({
                "project": "demo",
                "local-storage-path": 42,
            })),
            "deadbeef",
        ) {
            Ok(_) => panic!("expected path type error"),
            Err(err) => err,
        };
        assert_eq!(non_string_path, "'local-storage-path' must be a string");

        let relative_path = match lookup_local_saved_state(
            Path::new("/tmp"),
            &saved_state_config(json!({
                "project": "demo",
                "local-storage-path": "relative/cache",
            })),
            "deadbeef",
        ) {
            Ok(_) => panic!("expected absolute-path error"),
            Err(err) => err,
        };
        assert_eq!(
            relative_path,
            "'local-storage-path' must be an absolute path"
        );

        let non_string_project = match lookup_local_saved_state(
            Path::new("/tmp"),
            &saved_state_config(json!({
                "project": 7,
                "local-storage-path": "/tmp/cache",
            })),
            "deadbeef",
        ) {
            Ok(_) => panic!("expected project type error"),
            Err(err) => err,
        };
        assert_eq!(non_string_project, "'project' must be a string");
    }

    #[test]
    fn lookup_local_saved_state_rejects_invalid_optional_fields() {
        let bad_metadata = match lookup_local_saved_state(
            Path::new("/tmp"),
            &saved_state_config(json!({
                "project": "demo",
                "local-storage-path": "/tmp/cache",
                "project-metadata": 7,
            })),
            "deadbeef",
        ) {
            Ok(_) => panic!("expected metadata type error"),
            Err(err) => err,
        };
        assert_eq!(bad_metadata, "'project-metadata' must be a string");

        let type_error = match lookup_local_saved_state(
            Path::new("/tmp"),
            &saved_state_config(json!({
                "project": "demo",
                "local-storage-path": "/tmp/cache",
                "max-commits": "ten",
            })),
            "deadbeef",
        ) {
            Ok(_) => panic!("expected max-commits type error"),
            Err(err) => err,
        };
        assert_eq!(type_error, "'max-commits' must be an integer");

        for invalid in [json!(0), json!(-1)] {
            let err = match lookup_local_saved_state(
                Path::new("/tmp"),
                &saved_state_config(json!({
                    "project": "demo",
                    "local-storage-path": "/tmp/cache",
                    "max-commits": invalid,
                })),
                "deadbeef",
            ) {
                Ok(_) => panic!("expected max-commits error"),
                Err(err) => err,
            };
            assert_eq!(err, "'max-commits' must be a positive integer");
        }
    }
}
</file>

<file path="crates/watchman/src/session.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::{BTreeMap, BTreeSet, HashSet};

use serde_json::Value;

use crate::subscription::SubscriptionRegistry;

pub(crate) const MAX_PENDING_UNILATERAL: usize = 256;

#[derive(Debug)]
pub struct ClientSession {
    seen_subscriptions: HashSet<String>,
    subscriptions: SubscriptionRegistry,
    asserted_states: BTreeMap<String, BTreeSet<String>>,
    unilateral_queue: Vec<Value>,
    client_is_owner: bool,
}

impl Default for ClientSession {
    fn default() -> Self {
        Self {
            seen_subscriptions: HashSet::new(),
            subscriptions: SubscriptionRegistry::default(),
            asserted_states: BTreeMap::new(),
            unilateral_queue: Vec::new(),
            client_is_owner: true,
        }
    }
}

impl ClientSession {
    pub fn has_seen_subscription(&self, name: &str) -> bool {
        self.seen_subscriptions.contains(name)
    }

    pub fn remember_subscription(&mut self, name: &str) {
        self.seen_subscriptions.insert(name.to_string());
    }

    pub fn forget_subscription(&mut self, name: &str) {
        self.seen_subscriptions.remove(name);
    }

    pub fn subscriptions(&self) -> &SubscriptionRegistry {
        &self.subscriptions
    }

    pub fn subscriptions_mut(&mut self) -> &mut SubscriptionRegistry {
        &mut self.subscriptions
    }

    pub fn replace_subscriptions(&mut self, subscriptions: SubscriptionRegistry) {
        self.seen_subscriptions
            .retain(|name| subscriptions.subscriptions.contains_key(name));
        self.subscriptions = subscriptions;
    }

    pub fn remove_subscriptions_for_root(&mut self, root: &str) {
        let removed = self
            .subscriptions
            .subscriptions
            .iter()
            .filter(|(_, entry)| entry.root == root)
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>();
        self.subscriptions
            .subscriptions
            .retain(|_, entry| entry.root != root);
        for name in removed {
            self.forget_subscription(&name);
        }
    }

    pub fn asserted_states(&self) -> &BTreeMap<String, BTreeSet<String>> {
        &self.asserted_states
    }

    pub fn owns_asserted_state(&self, root: &str, name: &str) -> bool {
        self.asserted_states
            .get(root)
            .is_some_and(|states| states.contains(name))
    }

    pub fn remember_asserted_state(&mut self, root: &str, name: &str) {
        self.asserted_states
            .entry(root.to_string())
            .or_default()
            .insert(name.to_string());
    }

    pub fn forget_asserted_state(&mut self, root: &str, name: &str) {
        if let Some(states) = self.asserted_states.get_mut(root) {
            states.remove(name);
            if states.is_empty() {
                self.asserted_states.remove(root);
            }
        }
    }

    pub fn queue_unilateral(&mut self, payload: Value) {
        let _ = self.try_queue_unilateral(payload);
    }

    pub(crate) fn try_queue_unilateral(&mut self, payload: Value) -> bool {
        if self.unilateral_queue.len() >= MAX_PENDING_UNILATERAL {
            return false;
        }
        self.unilateral_queue.push(payload);
        true
    }

    pub fn poll_unilateral(&mut self) -> Vec<Value> {
        std::mem::take(&mut self.unilateral_queue)
    }

    pub fn drop_privileges(&mut self) -> bool {
        self.client_is_owner = false;
        self.client_is_owner
    }

    pub fn is_owner(&self) -> bool {
        self.client_is_owner
    }

    pub fn debug_status(&self) -> serde_json::Value {
        serde_json::json!({
            "state": "idle",
            "owner": self.client_is_owner,
            "subscriptions": self.subscriptions.subscriptions.len(),
        })
    }
}

#[derive(Debug, Default)]
pub struct SessionResponse {
    immediate: Vec<Value>,
}

impl SessionResponse {
    pub fn immediate(immediate: Vec<Value>) -> Self {
        Self { immediate }
    }

    pub fn envelopes(self) -> Vec<Value> {
        self.immediate
    }
}
</file>

<file path="crates/watchman/src/state.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::sync::OnceLock;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecrawlInfo {
    pub reason: String,
    pub at_tick: u64,
    pub warning: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClockIdentity {
    start_time: u64,
    pid: u32,
    root_number: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClockState {
    identity: ClockIdentity,
    tick: u64,
    fresh_instance: bool,
    recrawl: Option<RecrawlInfo>,
}

impl ClockState {
    pub fn new(root_number: u64) -> Self {
        Self {
            identity: ClockIdentity {
                start_time: process_start_time(),
                pid: std::process::id(),
                root_number,
            },
            tick: 0,
            fresh_instance: true,
            recrawl: None,
        }
    }

    pub fn clock_prefix(&self) -> String {
        format!(
            "c:{}:{}:{}",
            self.identity.start_time, self.identity.pid, self.identity.root_number
        )
    }

    pub fn current_clock_string(&self) -> String {
        self.render_tick_clock(self.tick)
    }

    pub fn render_tick_clock(&self, tick: u64) -> String {
        format!("{}:{}", self.clock_prefix(), tick)
    }

    pub fn tick(&self) -> u64 {
        self.tick
    }

    pub fn is_fresh_instance(&self) -> bool {
        self.fresh_instance
    }

    pub fn recrawl_info(&self) -> Option<RecrawlInfo> {
        self.recrawl.clone()
    }

    pub fn query_is_fresh_instance(&self, since: Option<&str>) -> bool {
        let Some(since) = since else {
            return true;
        };

        if since == self.current_clock_string() {
            return false;
        }

        if self.fresh_instance {
            return true;
        }

        let Some(parsed) = parse_clock(since) else {
            return true;
        };

        match parsed {
            ParsedClock::Current {
                start_time,
                pid,
                root_number,
                tick,
            } => {
                start_time != self.identity.start_time
                    || pid != self.identity.pid
                    || root_number != self.identity.root_number
                    || tick > self.tick
            }
            ParsedClock::Legacy { .. } | ParsedClock::NamedCursor(_) => true,
        }
    }

    pub fn resolve_since_boundary(
        &self,
        since: Option<&str>,
        last_age_out_tick: u64,
        named_cursor_tick: Option<u64>,
    ) -> (Option<u64>, bool) {
        let Some(since) = since else {
            return (None, true);
        };

        if since == self.current_clock_string() {
            return (Some(self.tick), false);
        }

        match parse_clock(since) {
            Some(ParsedClock::Current {
                start_time,
                pid,
                root_number,
                tick,
            }) => {
                let same_root = start_time == self.identity.start_time
                    && pid == self.identity.pid
                    && root_number == self.identity.root_number;
                if !same_root {
                    return (Some(0), true);
                }
                if tick > self.tick {
                    return (Some(0), false);
                }

                let is_fresh_instance = self.fresh_instance || tick < last_age_out_tick;
                (
                    Some(if is_fresh_instance { 0 } else { tick }),
                    is_fresh_instance,
                )
            }
            Some(ParsedClock::Legacy { .. }) => (Some(0), true),
            Some(ParsedClock::NamedCursor(_)) => {
                let tick = named_cursor_tick.unwrap_or(0);
                let is_fresh_instance =
                    named_cursor_tick.is_none() || self.fresh_instance || tick < last_age_out_tick;
                (
                    Some(if is_fresh_instance { 0 } else { tick }),
                    is_fresh_instance,
                )
            }
            None => (None, true),
        }
    }

    pub fn advance_tick(&mut self) -> u64 {
        self.tick += 1;
        self.fresh_instance = false;
        self.tick
    }

    pub fn mark_recrawl(&mut self, reason: impl Into<String>, warning: Option<String>) {
        self.recrawl = Some(RecrawlInfo {
            reason: reason.into(),
            at_tick: self.tick,
            warning,
        });
        self.tick = 0;
        self.fresh_instance = true;
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ParsedClock {
    Current {
        start_time: u64,
        pid: u32,
        root_number: u64,
        tick: u64,
    },
    Legacy {
        generation: u64,
        tick: u64,
    },
    NamedCursor(String),
}

pub fn parse_clock(clock: &str) -> Option<ParsedClock> {
    if let Some(cursor) = clock.strip_prefix("n:") {
        return Some(ParsedClock::NamedCursor(cursor.to_string()));
    }

    let mut parts = clock.split(':');
    if parts.next()? != "c" {
        return None;
    }

    let first = parts.next()?;
    let second = parts.next()?;
    let third = parts.next()?;

    if let Some(fourth) = parts.next() {
        if parts.next().is_some() {
            return None;
        }
        return Some(ParsedClock::Current {
            start_time: first.parse().ok()?,
            pid: second.parse().ok()?,
            root_number: third.parse().ok()?,
            tick: fourth.parse().ok()?,
        });
    }

    Some(ParsedClock::Legacy {
        generation: first.parse().ok()?,
        tick: second.parse().ok()?,
    })
}

fn process_start_time() -> u64 {
    static START_TIME: OnceLock<u64> = OnceLock::new();
    *START_TIME.get_or_init(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    })
}
</file>

<file path="Cargo.toml">
[workspace]
members = [
  "crates/serde_bser",
  "crates/watchman-client",
  "crates/unison-fsmonitor",
  "crates/watchman",
]
default-members = [
  "crates/serde_bser",
  "crates/watchman-client",
  "crates/unison-fsmonitor",
  "crates/watchman",
]
resolver = "3"
</file>

<file path=".scratch/production-readiness/map.md">
## Destination

Ship a credible v0.1.0 for trusted single-user Linux and macOS installations. Completion means the supported daemon, Rust client, BSER codec, and `unison-fsmonitor` paths are bounded where ordinary input can grow memory, owner-only, reproducible, safely diagnosable, and verified before release publication.

## Ticket graph

- [01 — Bound daemon request frames](issues/01-bound-daemon-request-frames.md) — no blockers.
- [02 — Bound helper protocol input](issues/02-bound-helper-protocol-input.md) — no blockers.
- [03 — Bound subscription delivery](issues/03-bound-subscription-delivery.md) — no blockers.
- [04 — Ignore unusable convenience state](issues/04-ignore-unusable-convenience-state.md) — no blockers.
- [05 — Stabilize real-Unison acceptance](issues/05-stabilize-real-unison-acceptance.md) — no blockers.
- [06 — Enforce owner-only runtime sockets](issues/06-enforce-owner-only-runtime-sockets.md) — no blockers.
- [07 — Make diagnostics safe to share](issues/07-make-diagnostics-safe-to-share.md) — no blockers.
- [08 — Lock and audit release dependencies](issues/08-lock-and-audit-release-dependencies.md) — no blockers.
- [09 — Verify archives before publication](issues/09-verify-archives-before-publication.md) — blocked by 08.
- [10 — Prove the documented launch path](issues/10-prove-the-documented-launch-path.md) — blocked by 01–09.

The initial frontier is 01–08. Ticket 09 follows 08; ticket 10 is the final release proof.

## Decisions retained

- Release Linux x86_64 and macOS x86_64/arm64 archives for owner-only local use.
- Keep the 16 MiB daemon request limit, 64 KiB helper line limit, existing helper overflow-to-rescan behaviour, and bounded subscription delivery.
- Treat persisted protocol state as disposable convenience state, not user data.
- Commit `Cargo.lock`, run one vulnerability advisory gate, and verify exact archives before publishing their assets or Homebrew update.
- Use `watchman diag` as the supported shareable diagnostic path.

## Deferred until evidence requires it

- Exact partial-read/write deadlines, a fixed connection cap, admission queues, and proxy-permit accounting.
- Crash-durable state replacement, backup naming, collision handling, and transactional mutation rollback.
- A stable diagnostic schema, expanded resource-pressure telemetry, and a log-rotation contract.
- Severity/fixability policy, advisory-database freshness governance, unmaintained/yanked-crate policy, and the StructOpt migration.
- Formal publication authorities, approval layers, retained-evidence inventories, withdrawal machinery, and post-launch scale gates.
- Windows artifacts, multi-user sockets, remote transport, signing, SBOMs, provenance, metrics, SLOs, and full upstream parity.
</file>

<file path="crates/serde_bser/src/de/test.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::Cursor;

use maplit::hashmap;
use serde::Deserialize;

use crate::de::Bunser;
use crate::de::SliceRead;
use crate::from_reader;
use crate::from_slice;
use crate::header::BSER_ARRAY;
use crate::header::BSER_FALSE;
use crate::header::BSER_OBJECT;
use crate::header::BSER_TRUE;
use crate::header::BSER_UTF8STRING;

const BASIC_V1_SERIALIZED: &[u8] = b"\x00\x01\x053\x00\x00\x00\x01\x03\x03\r\x03\x04name\
                                  \r\x03\x08watchman\r\x03\x06values\x00\x03\x03\x03\x07\
                                  \x03*\x04\x00\x04\r\x03\x07enabled\x08";

#[derive(Debug, Eq, PartialEq)]
struct V1Fixture {
    name: Vec<u8>,
    values: Vec<i64>,
    enabled: bool,
}

fn decode_utf8string(bunser: &mut Bunser<SliceRead<'_>>) -> Vec<u8> {
    assert_eq!(bunser.peek().unwrap(), BSER_UTF8STRING);
    bunser.discard();
    let len = bunser.check_next_int().unwrap();
    bunser.read_bytes(len).unwrap().get_ref().to_vec()
}

fn decode_array_of_ints(bunser: &mut Bunser<SliceRead<'_>>) -> Vec<i64> {
    assert_eq!(bunser.peek().unwrap(), BSER_ARRAY);
    bunser.discard();
    let len = bunser.check_next_int().unwrap();
    (0..len).map(|_| bunser.check_next_int().unwrap()).collect()
}

fn decode_bool(bunser: &mut Bunser<SliceRead<'_>>) -> bool {
    match bunser.peek().unwrap() {
        BSER_TRUE => {
            bunser.discard();
            true
        }
        BSER_FALSE => {
            bunser.discard();
            false
        }
        other => panic!("unexpected bool byte: {other}"),
    }
}

// For "from_reader" data in owned and for "from_slice" data is borrowed

#[derive(Debug, Deserialize, Eq, Hash, PartialEq)]
struct Bytestring<'a>(#[serde(borrow)] Cow<'a, [u8]>);

impl<'a> From<&'a [u8]> for Bytestring<'a> {
    fn from(value: &'a [u8]) -> Self {
        Bytestring(Cow::Borrowed(value))
    }
}

impl<'a, 'b> PartialEq<&'b [u8]> for Bytestring<'a> {
    fn eq(&self, rhs: &&'b [u8]) -> bool {
        self.0 == *rhs
    }
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
struct BytestringArray<'a>(#[serde(borrow)] Vec<Bytestring<'a>>);

#[derive(Debug, Deserialize, Eq, PartialEq)]
struct BytestringObject<'a>(#[serde(borrow)] HashMap<Bytestring<'a>, Bytestring<'a>>);

#[derive(Debug, Deserialize, Eq, PartialEq)]
struct TwoBytestrings<'a>(
    #[serde(borrow)] Bytestring<'a>,
    #[serde(borrow)] Bytestring<'a>,
);

#[derive(Debug, Deserialize, Eq, PartialEq)]
#[allow(clippy::enum_variant_names)]
enum BytestringVariant<'a> {
    TestUnit,
    TestNewtype(Bytestring<'a>),
    TestTuple(
        #[serde(borrow)] Bytestring<'a>,
        #[serde(borrow)] Bytestring<'a>,
    ),
    TestStruct {
        #[serde(borrow)]
        abc: Bytestring<'a>,
        #[serde(borrow)]
        def: Bytestring<'a>,
    },
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
#[allow(clippy::enum_variant_names)]
enum StringVariant {
    TestUnit,
    TestNewtype(String),
    TestTuple(String, String),
    TestStruct { abc: String, def: String },
}

#[test]
fn test_bunser_decodes_v1_fixture_payload() {
    assert_eq!(BASIC_V1_SERIALIZED[1], 1);
    assert_eq!(
        i32::from_le_bytes(BASIC_V1_SERIALIZED[3..7].try_into().unwrap()),
        51
    );

    let mut bunser = Bunser::new(SliceRead::new(&BASIC_V1_SERIALIZED[7..]));

    assert_eq!(bunser.peek().unwrap(), BSER_OBJECT);
    bunser.discard();
    assert_eq!(bunser.check_next_int().unwrap(), 3);

    let decoded = V1Fixture {
        name: {
            assert_eq!(decode_utf8string(&mut bunser), b"name");
            decode_utf8string(&mut bunser)
        },
        values: {
            assert_eq!(decode_utf8string(&mut bunser), b"values");
            decode_array_of_ints(&mut bunser)
        },
        enabled: {
            assert_eq!(decode_utf8string(&mut bunser), b"enabled");
            decode_bool(&mut bunser)
        },
    };

    assert_eq!(
        decoded,
        V1Fixture {
            name: b"watchman".to_vec(),
            values: vec![7, 42, 1024],
            enabled: true,
        }
    );
    assert_eq!(bunser.read_count() as usize, BASIC_V1_SERIALIZED.len() - 7);
}

#[test]
fn test_basic_array() {
    let bser_v2 =
        b"\x00\x02\x00\x00\x00\x00\x05\x11\x00\x00\x00\x00\x03\x02\x02\x03\x03Tom\x02\x03\x05Jerry";
    let decoded = from_slice::<BytestringArray<'_>>(bser_v2).unwrap();
    assert_eq!(decoded.0, vec![&b"Tom"[..], &b"Jerry"[..]]);

    let reader = Cursor::new(bser_v2.to_vec());
    let decoded: Vec<String> = from_reader(reader).unwrap();
    let expected = vec!["Tom", "Jerry"];
    assert_eq!(decoded, expected);
}

#[test]
fn test_basic_object() {
    let bser_v2 =
        b"\x00\x02\x00\x00\x00\x00\x05\x0f\x00\x00\x00\x01\x03\x01\x02\x03\x03abc\x02\x03\x03def";
    let decoded = from_slice::<BytestringObject<'_>>(bser_v2).unwrap();
    let expected = hashmap! {
        Bytestring::from(&b"abc"[..]) => Bytestring::from(&b"def"[..])
    };
    assert_eq!(decoded.0, expected);

    let reader = Cursor::new(bser_v2.to_vec());
    let decoded: HashMap<String, String> = from_reader(reader).unwrap();
    let expected = hashmap! {
        "abc".into() => "def".into()
    };
    assert_eq!(decoded, expected);
}

#[test]
fn test_basic_tuple() {
    let bser_v2 =
        b"\x00\x02\x00\x00\x00\x00\x05\x11\x00\x00\x00\x00\x03\x02\x02\x03\x03Tom\x02\x03\x05Jerry";
    let decoded = from_slice::<TwoBytestrings<'_>>(bser_v2).unwrap();
    assert_eq!(decoded.0, &b"Tom"[..]);
    assert_eq!(decoded.1, &b"Jerry"[..]);

    let reader = Cursor::new(bser_v2.to_vec());
    let decoded: (String, String) = from_reader(reader).unwrap();
    let expected: (String, String) = ("Tom".into(), "Jerry".into());
    assert_eq!(decoded, expected);
}

#[test]
fn test_bare_variant() {
    // "TestUnit"
    let bser_v2 = b"\x00\x02\x00\x00\x00\x00\x05\x0b\x00\x00\x00\x02\x03\x08TestUnit";
    let decoded = from_slice::<BytestringVariant<'_>>(bser_v2).unwrap();
    assert_eq!(decoded, BytestringVariant::TestUnit);

    let reader = Cursor::new(bser_v2.to_vec());
    let decoded: StringVariant = from_reader(reader).unwrap();
    assert_eq!(decoded, StringVariant::TestUnit);
}

#[test]
fn test_unit_variant() {
    // {"TestUnit": null}
    let bser_v2 = b"\x00\x02\x00\x00\x00\x00\x05\x0f\x00\x00\x00\x01\x03\x01\x02\x03\x08TestUnit\n";
    let decoded = from_slice::<BytestringVariant<'_>>(bser_v2).unwrap();
    assert_eq!(decoded, BytestringVariant::TestUnit);

    let reader = Cursor::new(bser_v2.to_vec());
    let decoded: StringVariant = from_reader(reader).unwrap();
    assert_eq!(decoded, StringVariant::TestUnit);
}

#[test]
fn test_newtype_variant() {
    // {"TestNewtype": "foobar"}
    let bser_v2 =
        b"\x00\x02\x00\x00\x00\x00\x05\x1a\x00\x00\x00\x01\x03\x01\x02\x03\x0bTestNewtype\
                    \x02\x03\x06foobar";
    let decoded = from_slice::<BytestringVariant<'_>>(bser_v2).unwrap();
    assert_eq!(
        decoded,
        BytestringVariant::TestNewtype((&b"foobar"[..]).into())
    );

    let reader = Cursor::new(bser_v2.to_vec());
    let decoded: StringVariant = from_reader(reader).unwrap();
    assert_eq!(decoded, StringVariant::TestNewtype("foobar".into()));
}

#[test]
fn test_tuple_variant() {
    // {"TestTuple": ["foo", "bar"]}
    let bser_v2 = b"\x00\x02\x00\x00\x00\x00\x05\x1e\x00\x00\x00\x01\x03\x01\x02\x03\tTestTuple\
                    \x00\x03\x02\x02\x03\x03foo\x02\x03\x03bar";
    let decoded = from_slice::<BytestringVariant<'_>>(bser_v2).unwrap();
    assert_eq!(
        decoded,
        BytestringVariant::TestTuple((&b"foo"[..]).into(), (&b"bar"[..]).into())
    );

    let reader = Cursor::new(bser_v2.to_vec());
    let decoded: StringVariant = from_reader(reader).unwrap();
    assert_eq!(
        decoded,
        StringVariant::TestTuple("foo".into(), "bar".into())
    );
}

#[test]
fn test_struct_variant() {
    // {"TestStruct": {"abc": "foo", "def": "bar"}}
    let bser_v2 = b"\x00\x02\x00\x00\x00\x00\x05+\x00\x00\x00\x01\x03\x01\x02\x03\nTestStruct\
                    \x01\x03\x02\x02\x03\x03abc\x02\x03\x03foo\x02\x03\x03def\x02\x03\x03bar";
    let decoded = from_slice::<BytestringVariant<'_>>(bser_v2).unwrap();
    assert_eq!(
        decoded,
        BytestringVariant::TestStruct {
            abc: (&b"foo"[..]).into(),
            def: (&b"bar"[..]).into(),
        }
    );

    let reader = Cursor::new(bser_v2.to_vec());
    let decoded: StringVariant = from_reader(reader).unwrap();
    assert_eq!(
        decoded,
        StringVariant::TestStruct {
            abc: "foo".into(),
            def: "bar".into(),
        }
    );
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
struct BytestringTemplateObject<'a> {
    abc: i32,
    #[serde(borrow)]
    def: Option<Bytestring<'a>>,
    ghi: Option<i64>,
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
struct TemplateObject {
    abc: i32,
    def: Option<String>,
    ghi: Option<i64>,
}

#[test]
fn test_template() {
    // Logical expansion of this template:
    // [
    //   {"abc": 123, "def": "bar", "ghi": null},
    //   {"abc": 456,               "ghi": 789},
    // ]
    //
    // The second "def" is skipped.
    let bser_v2 = b"\x00\x02\x00\x00\x00\x00\x05(\x00\x00\x00\x0b\x00\x03\x03\x02\x03\x03abc\x02\
                    \x03\x03def\x02\x03\x03ghi\x03\x02\x03{\x02\x03\x03bar\n\x04\xc8\x01\x0c\x04\
                    \x15\x03";
    let decoded = from_slice::<Vec<BytestringTemplateObject<'_>>>(bser_v2).unwrap();
    assert_eq!(
        decoded,
        vec![
            BytestringTemplateObject {
                abc: 123,
                def: Some((&b"bar"[..]).into()),
                ghi: None,
            },
            BytestringTemplateObject {
                abc: 456,
                def: None,
                ghi: Some(789),
            },
        ]
    );

    let reader = Cursor::new(bser_v2.to_vec());
    let decoded: Vec<TemplateObject> = from_reader(reader).unwrap();
    assert_eq!(
        decoded,
        vec![
            TemplateObject {
                abc: 123,
                def: Some("bar".into()),
                ghi: None,
            },
            TemplateObject {
                abc: 456,
                def: None,
                ghi: Some(789),
            },
        ]
    );
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum RequestResult<T, E> {
    Error(E),
    Ok(T),
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct FileInfo {
    name: String,
    size: u32,
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct Files {
    files: Vec<FileInfo>,
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct RequestError {
    error: String,
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct BytestringFileInfo<'a> {
    #[serde(borrow)]
    name: Bytestring<'a>,
    size: u32,
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct BytestringFiles<'a> {
    #[serde(borrow)]
    files: Vec<BytestringFileInfo<'a>>,
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct BytestringRequestError<'a> {
    #[serde(borrow)]
    error: Bytestring<'a>,
}

#[test]
fn test_compact_arrays() {
    // {
    //  "files": [
    //      {
    //          "name": "fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug",
    //          "size": 384
    //      },
    //      {
    //          "name": "fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug/deps",
    //          "size": 3200
    //      },
    //   ]
    // }

    let bser_v2 = b"\x00\x02\x00\x00\x00\x00\x04\xeb\x00\x01\x03\x04\x02\x03\x05files\x0b\x00\x03\x02\x0d\x03\x04name\x0d\x03\x04size\x03\x02\x02\x038fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug\x04\x80\x01\x02\x03\x3dfbcode/scm/hg/lib/hg_watchman_client/tester/target/debug/deps\x04\x80\x0c\x02\x03\x05clock\x0d\x03\x19c\x3a1525428959\x3a45796\x3a2\x3a7717\x02\x03\x11is_fresh_instance\x09\x02\x03\x07version\x0d\x03\x054.9.1";

    let decoded = from_slice::<BytestringFiles<'_>>(bser_v2).unwrap();

    assert_eq!(
        decoded,
        BytestringFiles {
            files: vec![
                BytestringFileInfo {
                    name: (&b"fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug"[..]).into(),
                    size: 384,
                },
                BytestringFileInfo {
                    name: (&b"fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug/deps"[..])
                        .into(),
                    size: 3200,
                },
            ],
        }
    );

    let reader = Cursor::new(bser_v2.to_vec());
    let decoded: Files = from_reader(reader).unwrap();

    assert_eq!(
        decoded,
        Files {
            files: vec![
                FileInfo {
                    name: "fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug".into(),
                    size: 384,
                },
                FileInfo {
                    name: "fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug/deps".into(),
                    size: 3200,
                },
            ],
        }
    );
}

#[test]
fn test_compact_arrays_untagged_enum() {
    let bser_v2 = b"\x00\x02\x00\x00\x00\x00\x04\xeb\x00\x01\x03\x04\x02\x03\x05files\x0b\x00\x03\x02\x0d\x03\x04name\x0d\x03\x04size\x03\x02\x02\x038fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug\x04\x80\x01\x02\x03\x3dfbcode/scm/hg/lib/hg_watchman_client/tester/target/debug/deps\x04\x80\x0c\x02\x03\x05clock\x0d\x03\x19c\x3a1525428959\x3a45796\x3a2\x3a7717\x02\x03\x11is_fresh_instance\x09\x02\x03\x07version\x0d\x03\x054.9.1";

    let decoded =
        from_slice::<RequestResult<BytestringFiles<'_>, BytestringRequestError<'_>>>(bser_v2)
            .unwrap();

    assert_eq!(
        decoded,
        RequestResult::Ok(BytestringFiles {
            files: vec![
                BytestringFileInfo {
                    name: (&b"fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug"[..]).into(),
                    size: 384,
                },
                BytestringFileInfo {
                    name: (&b"fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug/deps"[..])
                        .into(),
                    size: 3200,
                },
            ],
        })
    );

    let reader = Cursor::new(bser_v2.to_vec());

    let decoded: RequestResult<Files, RequestError> = from_reader(reader).unwrap();

    assert_eq!(
        decoded,
        RequestResult::Ok(Files {
            files: vec![
                FileInfo {
                    name: "fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug".into(),
                    size: 384,
                },
                FileInfo {
                    name: "fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug/deps".into(),
                    size: 3200,
                },
            ],
        })
    );
}

#[test]
// non compact arrays
fn test_arrays() {
    // {
    //    "files": [
    //      {
    //          "name": "fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug",
    //          "size": 384
    //      },
    //      {
    //          "name": "fbcode/scm/hg/lib/hg_watchman_client/tester",
    //          "size": 224
    //      }
    //    ]
    // }

    let bser_v2 = b"\x00\x02\x00\x00\x00\x00\x04\xea\x00\x01\x03\x04\x02\x03\x07version\x02\x03\x054.9.1\x02\x03\x11is_fresh_instance\x09\x02\x03\x05clock\x02\x03\x19c\x3a1525428959\x3a45796\x3a2\x3a9642\x02\x03\x05files\x00\x03\x02\x01\x03\x02\x02\x03\x04size\x04\x80\x01\x02\x03\x04name\x02\x038fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug\x01\x03\x02\x02\x03\x04size\x04\xe0\x00\x02\x03\x04name\x02\x03\x2bfbcode/scm/hg/lib/hg_watchman_client/tester";

    let decoded = from_slice::<BytestringFiles<'_>>(bser_v2).unwrap();

    assert_eq!(
        decoded,
        BytestringFiles {
            files: vec![
                BytestringFileInfo {
                    name: (&b"fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug"[..]).into(),
                    size: 384,
                },
                BytestringFileInfo {
                    name: (&b"fbcode/scm/hg/lib/hg_watchman_client/tester"[..]).into(),
                    size: 224,
                },
            ],
        }
    );

    let reader = Cursor::new(bser_v2.to_vec());
    let decoded: Files = from_reader(reader).unwrap();

    assert_eq!(
        decoded,
        Files {
            files: vec![
                FileInfo {
                    name: "fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug".into(),
                    size: 384,
                },
                FileInfo {
                    name: "fbcode/scm/hg/lib/hg_watchman_client/tester".into(),
                    size: 224,
                },
            ],
        }
    );
}

#[test]
// non compact arrays
fn test_arrays_untagged_enum() {
    let bser_v2 = b"\x00\x02\x00\x00\x00\x00\x04\xea\x00\x01\x03\x04\x02\x03\x07version\x02\x03\x054.9.1\x02\x03\x11is_fresh_instance\x09\x02\x03\x05clock\x02\x03\x19c\x3a1525428959\x3a45796\x3a2\x3a9642\x02\x03\x05files\x00\x03\x02\x01\x03\x02\x02\x03\x04size\x04\x80\x01\x02\x03\x04name\x02\x038fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug\x01\x03\x02\x02\x03\x04size\x04\xe0\x00\x02\x03\x04name\x02\x03\x2bfbcode/scm/hg/lib/hg_watchman_client/tester";

    let decoded =
        from_slice::<RequestResult<BytestringFiles<'_>, BytestringRequestError<'_>>>(bser_v2)
            .unwrap();

    assert_eq!(
        decoded,
        RequestResult::Ok(BytestringFiles {
            files: vec![
                BytestringFileInfo {
                    name: (&b"fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug"[..]).into(),
                    size: 384,
                },
                BytestringFileInfo {
                    name: (&b"fbcode/scm/hg/lib/hg_watchman_client/tester"[..]).into(),
                    size: 224,
                },
            ],
        })
    );

    let reader = Cursor::new(bser_v2.to_vec());
    let decoded: RequestResult<Files, RequestError> = from_reader(reader).unwrap();

    assert_eq!(
        decoded,
        RequestResult::Ok(Files {
            files: vec![
                FileInfo {
                    name: "fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug".into(),
                    size: 384,
                },
                FileInfo {
                    name: "fbcode/scm/hg/lib/hg_watchman_client/tester".into(),
                    size: 224,
                },
            ],
        })
    );
}
</file>

<file path="crates/watchman/src/scm/mod.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub mod git;
pub mod mercurial;

const SCM_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScmQueryResult {
    pub mergebase_with: String,
    pub mergebase: String,
    pub changed_files: BTreeSet<PathBuf>,
    pub always_include_directories_supported: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ScmKind {
    Git,
    Mercurial,
}

#[derive(Clone, Debug)]
struct ScmRepo {
    kind: ScmKind,
    root: PathBuf,
}

pub fn query_changed_files(
    watched_root: &Path,
    mergebase_with: &str,
    request_id: Option<&str>,
) -> Result<ScmQueryResult, String> {
    let repo = detect_repo(watched_root).ok_or_else(|| {
        format!(
            "unable to detect supported SCM repository under {}",
            watched_root.display()
        )
    })?;
    let mergebase = match repo.kind {
        ScmKind::Git => git::merge_base(&repo.root, mergebase_with)?,
        ScmKind::Mercurial => mercurial::merge_base(&repo.root, mergebase_with, request_id)?,
    };
    let repo_paths = match repo.kind {
        ScmKind::Git => git::changed_files(&repo.root, &mergebase)?,
        ScmKind::Mercurial => mercurial::changed_files(&repo.root, &mergebase, request_id)?,
    };
    let changed_files = repo_paths
        .into_iter()
        .filter_map(|path| normalize_repo_output(&repo.root, watched_root, &path))
        .collect();
    Ok(ScmQueryResult {
        mergebase_with: mergebase_with.to_string(),
        mergebase,
        changed_files,
        always_include_directories_supported: false,
    })
}

pub fn changed_files_since(watched_root: &Path, commit: &str) -> Result<BTreeSet<PathBuf>, String> {
    let repo = detect_repo(watched_root).ok_or_else(|| {
        format!(
            "unable to detect supported SCM repository under {}",
            watched_root.display()
        )
    })?;
    let repo_paths = match repo.kind {
        ScmKind::Git => git::changed_files(&repo.root, commit)?,
        ScmKind::Mercurial => mercurial::changed_files(&repo.root, commit, None)?,
    };
    Ok(repo_paths
        .into_iter()
        .filter_map(|path| normalize_repo_output(&repo.root, watched_root, &path))
        .collect())
}

pub fn commits_prior_to_and_including(
    watched_root: &Path,
    commit: &str,
    max_commits: usize,
) -> Result<Vec<String>, String> {
    let repo = detect_repo(watched_root).ok_or_else(|| {
        format!(
            "unable to detect supported SCM repository under {}",
            watched_root.display()
        )
    })?;
    match repo.kind {
        ScmKind::Git => git::commits_prior_to_and_including(&repo.root, commit, max_commits),
        ScmKind::Mercurial => {
            mercurial::commits_prior_to_and_including(&repo.root, commit, max_commits)
        }
    }
}

fn detect_repo(watched_root: &Path) -> Option<ScmRepo> {
    for ancestor in watched_root.ancestors() {
        if ancestor.join(".git").exists() {
            return Some(ScmRepo {
                kind: ScmKind::Git,
                root: ancestor.to_path_buf(),
            });
        }
        if ancestor.join(".hg").is_dir() {
            return Some(ScmRepo {
                kind: ScmKind::Mercurial,
                root: ancestor.to_path_buf(),
            });
        }
    }
    None
}

fn normalize_repo_output(repo_root: &Path, watched_root: &Path, raw: &str) -> Option<PathBuf> {
    if raw.is_empty() || Path::new(raw).is_absolute() {
        return None;
    }
    let repo_relative = PathBuf::from(raw.replace('\\', "/"));
    if repo_relative
        .components()
        .any(|component| matches!(component, Component::ParentDir | Component::RootDir))
    {
        return None;
    }
    repo_root
        .join(repo_relative)
        .strip_prefix(watched_root)
        .ok()
        .filter(|path| !path.as_os_str().is_empty())
        .map(|path| path.components().collect())
}

pub(super) fn command_output(
    repo_root: &Path,
    program: &str,
    args: &[&str],
) -> Result<String, String> {
    command_output_with_env(repo_root, program, args, None)
}

pub(super) fn command_output_with_env(
    repo_root: &Path,
    program: &str,
    args: &[&str],
    extra_env: Option<(&str, &str)>,
) -> Result<String, String> {
    let output = command_output_bytes_with_env(repo_root, program, args, extra_env)?;
    Ok(String::from_utf8_lossy(&output).trim().to_string())
}

pub(super) fn command_output_bytes(
    repo_root: &Path,
    program: &str,
    args: &[&str],
) -> Result<Vec<u8>, String> {
    command_output_bytes_with_env(repo_root, program, args, None)
}

pub(super) fn command_output_bytes_with_env(
    repo_root: &Path,
    program: &str,
    args: &[&str],
    extra_env: Option<(&str, &str)>,
) -> Result<Vec<u8>, String> {
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(repo_root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some((key, value)) = extra_env {
        command.env(key, value);
    }
    let mut child = command
        .spawn()
        .map_err(|err| format!("failed to execute {program}: {err}"))?;

    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| format!("failed to capture {program} stdout"))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| format!("failed to capture {program} stderr"))?;
    let stdout_reader = std::thread::spawn(move || {
        let mut output = Vec::new();
        let result = stdout.read_to_end(&mut output);
        (result, output)
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut output = Vec::new();
        let result = stderr.read_to_end(&mut output);
        (result, output)
    });

    let deadline = Instant::now() + SCM_COMMAND_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "{program} timed out after {} seconds",
                    SCM_COMMAND_TIMEOUT.as_secs()
                ));
            }
            Err(err) => return Err(format!("failed to wait for {program}: {err}")),
        }
    };

    let stdout = join_output_reader(stdout_reader, program, "stdout")?;
    let stderr = join_output_reader(stderr_reader, program, "stderr")?;
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("{program} exited with status {status}")
        } else {
            stderr
        });
    }
    Ok(stdout)
}

pub(super) fn output_lines(output: String) -> Vec<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

pub(super) fn output_nul_paths(output: Vec<u8>) -> Vec<String> {
    output
        .split(|byte| *byte == b'\0')
        .filter(|path| !path.is_empty())
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect()
}

fn join_output_reader(
    reader: std::thread::JoinHandle<(std::io::Result<usize>, Vec<u8>)>,
    program: &str,
    stream_name: &str,
) -> Result<Vec<u8>, String> {
    let (result, output) = reader
        .join()
        .map_err(|_| format!("failed to join {program} {stream_name} reader"))?;
    result
        .map(|_| output)
        .map_err(|err| format!("failed to read {program} {stream_name}: {err}"))
}
</file>

<file path="crates/watchman/src/fs_detect.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io;
use std::path::Path;

pub fn detect_filesystem_type(path: &Path) -> io::Result<String> {
    #[cfg(target_os = "linux")]
    {
        detect_linux_filesystem_type(path)
    }

    #[cfg(not(target_os = "linux"))]
    {
        detect_non_linux_filesystem_type(path)
    }
}

pub fn detect_case_sensitivity(path: &Path) -> io::Result<bool> {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let canonical = std::fs::canonicalize(path)?;
        let path = CString::new(canonical.as_os_str().as_bytes()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "root path contains interior null byte",
            )
        })?;

        let result = unsafe { libc::pathconf(path.as_ptr(), libc::_PC_CASE_SENSITIVE) };
        if result == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(result != 0)
    }

    #[cfg(target_os = "windows")]
    {
        let _ = path;
        Ok(false)
    }

    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        let _ = path;
        Ok(true)
    }
}

#[cfg(target_os = "linux")]
fn detect_linux_filesystem_type(path: &Path) -> io::Result<String> {
    let canonical = std::fs::canonicalize(path)?;
    let canonical_text = canonical.to_string_lossy();
    let mounts = std::fs::read_to_string("/proc/self/mounts")?;

    let mut best_mount = "";
    let mut best_fs = "unknown";
    for line in mounts.lines() {
        let mut parts = line.split_whitespace();
        let _device = parts.next();
        let Some(mount_point) = parts.next() else {
            continue;
        };
        let Some(fs_type) = parts.next() else {
            continue;
        };

        let is_prefix = canonical_text == mount_point
            || canonical_text
                .strip_prefix(mount_point)
                .is_some_and(|tail| mount_point.ends_with('/') || tail.starts_with('/'));

        if is_prefix && mount_point.len() >= best_mount.len() {
            best_mount = mount_point;
            best_fs = fs_type;
        }
    }

    Ok(best_fs.to_string())
}

#[cfg(target_os = "macos")]
fn detect_non_linux_filesystem_type(path: &Path) -> io::Result<String> {
    use std::ffi::CStr;
    use std::ffi::CString;
    use std::mem::MaybeUninit;
    use std::os::unix::ffi::OsStrExt;

    let canonical = std::fs::canonicalize(path)?;
    let path = CString::new(canonical.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "root path contains interior null byte",
        )
    })?;

    let mut statfs = MaybeUninit::<libc::statfs>::uninit();
    let rc = unsafe { libc::statfs(path.as_ptr(), statfs.as_mut_ptr()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }

    let statfs = unsafe { statfs.assume_init() };
    let fstype = unsafe { CStr::from_ptr(statfs.f_fstypename.as_ptr()) };
    Ok(fstype.to_string_lossy().into_owned())
}

#[cfg(all(not(target_os = "linux"), not(target_os = "macos")))]
fn detect_non_linux_filesystem_type(path: &Path) -> io::Result<String> {
    let _ = path;
    Ok("unknown".to_string())
}
</file>

<file path="crates/watchman/src/named_pipe.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(windows)]
use std::io::Error as IoError;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::Path;

pub use watchman_client::named_pipe::NamedPipe;
use winapi::shared::winerror::{ERROR_PIPE_CONNECTED, ERROR_PIPE_LISTENING};
use winapi::um::handleapi::INVALID_HANDLE_VALUE;
use winapi::um::namedpipeapi::{ConnectNamedPipe, CreateNamedPipeW, SetNamedPipeHandleState};
use winapi::um::winbase::{
    PIPE_ACCESS_DUPLEX, PIPE_NOWAIT, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES,
    PIPE_WAIT,
};

/// A server-side named-pipe instance which can be polled for a client connection.
pub(crate) struct NamedPipeServer {
    file: std::fs::File,
}

impl NamedPipeServer {
    pub(crate) fn create(path: &Path) -> Result<Self, IoError> {
        let path = path
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>();
        let handle = unsafe {
            // SAFETY: `path` is NUL-terminated and remains valid for this call. The returned
            // handle is transferred immediately to `File`, which closes it on drop.
            CreateNamedPipeW(
                path.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_NOWAIT,
                PIPE_UNLIMITED_INSTANCES,
                4096,
                4096,
                0,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(IoError::last_os_error());
        }
        let file = unsafe {
            // SAFETY: CreateNamedPipeW returned an owned, valid handle which has not been
            // wrapped elsewhere. `File` assumes ownership and will close it exactly once.
            std::fs::File::from_raw_handle(handle as _)
        };
        Ok(Self { file })
    }

    /// Returns true after a client has connected, false while this instance is still listening.
    pub(crate) fn poll_connect(&mut self) -> Result<bool, IoError> {
        let result = unsafe {
            // SAFETY: the handle belongs to `self.file` and is valid for the duration of the
            // call. No overlapped operation is requested because the pipe uses PIPE_NOWAIT.
            ConnectNamedPipe(self.file.as_raw_handle() as _, std::ptr::null_mut())
        };
        if result != 0 {
            return self.set_blocking_mode().map(|()| true);
        }

        match IoError::last_os_error().raw_os_error() {
            Some(code) if code == ERROR_PIPE_CONNECTED as i32 => {
                self.set_blocking_mode().map(|()| true)
            }
            Some(code) if code == ERROR_PIPE_LISTENING as i32 => Ok(false),
            _ => Err(IoError::last_os_error()),
        }
    }

    fn set_blocking_mode(&self) -> Result<(), IoError> {
        let mut mode = PIPE_READMODE_BYTE | PIPE_WAIT;
        let result = unsafe {
            // SAFETY: the handle belongs to `self.file`; `mode` is a valid writable DWORD for
            // the duration of the call, and the remaining optional outputs are null.
            SetNamedPipeHandleState(
                self.file.as_raw_handle() as _,
                &mut mode,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if result == 0 {
            return Err(IoError::last_os_error());
        }
        Ok(())
    }

    pub(crate) fn into_file(self) -> std::fs::File {
        self.file
    }
}
</file>

<file path="crates/watchman/src/subscription.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;
use serde_json::json;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SubscriptionAction {
    NoSyncNeeded,
    Execute,
    Defer,
    Drop,
}

#[derive(Clone, Debug)]
pub struct SubscriptionEntry {
    pub root: String,
    pub query: Value,
    pub since_clock: String,
    pub since: Value,
    pub deferred: bool,
    pub dropped: bool,
    pub debug_paused: bool,
    pub defer: BTreeSet<String>,
    pub drop: BTreeSet<String>,
    pub defer_vcs: bool,
}

#[derive(Clone, Debug, Default)]
pub struct SubscriptionPolicies {
    pub defer: BTreeSet<String>,
    pub drop: BTreeSet<String>,
    pub defer_vcs: bool,
}

#[derive(Clone, Debug, Default)]
pub struct SubscriptionRegistry {
    pub subscriptions: BTreeMap<String, SubscriptionEntry>,
}

impl SubscriptionRegistry {
    pub fn register(
        &mut self,
        name: &str,
        root: String,
        query: Value,
        since: Value,
        policies: SubscriptionPolicies,
    ) -> Result<(), String> {
        if self.subscriptions.contains_key(name) {
            return Err(format!("subscription name '{}' is not unique", name));
        }
        let since_clock = since
            .as_str()
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| since.to_string());
        self.subscriptions.insert(
            name.to_string(),
            SubscriptionEntry {
                root,
                query,
                since_clock,
                since,
                deferred: false,
                dropped: false,
                debug_paused: false,
                defer: policies.defer,
                drop: policies.drop,
                defer_vcs: policies.defer_vcs,
            },
        );
        Ok(())
    }

    pub fn unsubscribe(&mut self, name: &str) {
        self.subscriptions.remove(name);
    }

    pub fn apply_action(&mut self, name: &str, action: SubscriptionAction, current_clock: &str) {
        if let Some(sub) = self.subscriptions.get_mut(name) {
            match action {
                SubscriptionAction::Drop => {
                    sub.since_clock = current_clock.to_string();
                    sub.since = json!(current_clock);
                    sub.dropped = true;
                }
                SubscriptionAction::Defer => {
                    sub.deferred = true;
                }
                SubscriptionAction::Execute | SubscriptionAction::NoSyncNeeded => {
                    sub.deferred = false;
                }
            }
        }
    }

    pub fn set_since_clock(&mut self, name: &str, clock: &str) {
        if let Some(sub) = self.subscriptions.get_mut(name) {
            sub.since_clock = clock.to_string();
            sub.since = json!(clock);
        }
    }

    pub fn set_since_value(&mut self, name: &str, since: Value) {
        if let Some(sub) = self.subscriptions.get_mut(name) {
            sub.since_clock = since
                .as_str()
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| since.to_string());
            sub.since = since;
        }
    }

    pub fn recompute_policies_for_root(
        &mut self,
        root: &str,
        asserted_states: &BTreeSet<String>,
        current_clock: &str,
    ) {
        for sub in self
            .subscriptions
            .values_mut()
            .filter(|entry| entry.root == root)
        {
            let should_drop = sub.drop.iter().any(|state| asserted_states.contains(state));
            let should_defer = !should_drop
                && sub
                    .defer
                    .iter()
                    .any(|state| asserted_states.contains(state));

            if should_drop {
                if !sub.dropped {
                    sub.since_clock = current_clock.to_string();
                    sub.since = json!(current_clock);
                }
                sub.dropped = true;
                sub.deferred = false;
                continue;
            }

            if sub.dropped {
                sub.since_clock = current_clock.to_string();
                sub.since = json!(current_clock);
            }

            sub.dropped = false;
            sub.deferred = should_defer;
        }
    }

    pub fn flush_summary(
        &mut self,
        root: &str,
        selected: Option<&BTreeSet<String>>,
    ) -> serde_json::Value {
        let mut synced = Vec::new();
        let mut no_sync_needed = Vec::new();
        let dropped: Vec<String> = self
            .subscriptions
            .iter_mut()
            .filter_map(|(name, sub)| {
                if sub.root != root {
                    return None;
                }
                if let Some(names) = selected {
                    if !names.contains(name) {
                        return None;
                    }
                }
                let was_dropped = sub.dropped;
                if !was_dropped && sub.deferred {
                    synced.push(name.clone());
                } else if !was_dropped {
                    no_sync_needed.push(name.clone());
                }
                was_dropped.then(|| name.clone())
            })
            .collect();
        json!({"synced": synced, "no_sync_needed": no_sync_needed, "dropped": dropped})
    }

    pub fn debug_set_paused(
        &mut self,
        paused: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<serde_json::Value, String> {
        for (name, value) in paused {
            if !self.subscriptions.contains_key(name) {
                return Err(format!(
                    "this client does not have a subscription named '{}'",
                    name
                ));
            }
            if !value.is_boolean() {
                return Err(format!(
                    "new value for subscription '{}' not a boolean",
                    name
                ));
            }
        }

        let mut states = serde_json::Map::new();
        for (name, value) in paused {
            let entry = self
                .subscriptions
                .get_mut(name)
                .expect("subscription checked above");
            let old = entry.debug_paused;
            let new = value.as_bool().expect("boolean checked above");
            entry.debug_paused = new;
            states.insert(name.clone(), json!({"old": old, "new": new}));
        }
        Ok(serde_json::Value::Object(states))
    }

    pub fn debug_subscriptions_for_root(&self, root: &str) -> serde_json::Value {
        serde_json::Value::Array(
            self.subscriptions
                .iter()
                .filter(|(_, entry)| entry.root == root)
                .map(|(name, entry)| {
                    json!({
                        "name": name,
                        "root": entry.root,
                        "since_clock": entry.since_clock,
                        "deferred": entry.deferred,
                        "dropped": entry.dropped,
                        "debug_paused": entry.debug_paused,
                        "last_responses": [],
                    })
                })
                .collect(),
        )
    }
}
</file>

<file path="crates/watchman/src/trigger.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;

use serde_json::{Value, json};

use crate::view::InMemoryView;
use crate::watcher::WatcherOutcome;

#[derive(Debug)]
struct TriggerEntry {
    definition: Value,
    since: Option<String>,
    running: Option<RunningTrigger>,
}

#[derive(Debug, Default)]
pub struct TriggerRegistry {
    roots: BTreeMap<PathBuf, BTreeMap<String, TriggerEntry>>,
    pending: BTreeMap<PathBuf, PendingTriggerWork>,
}

#[derive(Clone, Debug, Default)]
struct PendingTriggerWork {
    changed_paths: BTreeSet<String>,
    dirty: bool,
}

#[derive(Debug)]
struct RunningTrigger {
    child: Child,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TriggerDisposition {
    Created,
    Replaced,
    AlreadyDefined,
}

impl TriggerDisposition {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Replaced => "replaced",
            Self::AlreadyDefined => "already_defined",
        }
    }
}

impl TriggerRegistry {
    pub fn register(
        &mut self,
        root: &Path,
        trigger: Value,
        _current_clock: String,
    ) -> Result<(String, TriggerDisposition), String> {
        validate_trigger_definition(&trigger)?;
        let Some(name) = trigger
            .as_object()
            .and_then(|obj| obj.get("name"))
            .and_then(|value| value.as_str())
        else {
            return Err("invalid or missing name".to_string());
        };
        let name = name.to_string();

        let triggers = self.roots.entry(root.to_path_buf()).or_default();
        let disposition = match triggers.get(&name) {
            Some(existing) if existing.definition == trigger => TriggerDisposition::AlreadyDefined,
            Some(_) => TriggerDisposition::Replaced,
            None => TriggerDisposition::Created,
        };
        if disposition != TriggerDisposition::AlreadyDefined {
            triggers.insert(
                name.clone(),
                TriggerEntry {
                    definition: trigger,
                    since: None,
                    running: None,
                },
            );
            self.pending.entry(root.to_path_buf()).or_default().dirty = true;
        }
        Ok((name, disposition))
    }

    pub fn execute_matching(&mut self, root: &Path, view: Arc<InMemoryView>) -> Result<(), String> {
        let Some(triggers) = self.roots.get_mut(root) else {
            return Ok(());
        };

        for entry in triggers.values_mut() {
            reap_finished_trigger(entry)?;
            let previous_since = entry.since.clone();
            let current_clock = run_trigger(root, &view, entry, &previous_since)?;
            entry.since = Some(current_clock);
        }

        Ok(())
    }

    pub fn record_watcher_outcome(&mut self, root: &Path, outcome: &WatcherOutcome) {
        match outcome {
            WatcherOutcome::CancelRoot => {
                self.pending.remove(root);
            }
            WatcherOutcome::DesyncedRecrawl { .. } => {
                let pending = self.pending.entry(root.to_path_buf()).or_default();
                pending.dirty = true;
            }
            WatcherOutcome::ApplyEvents(changes) => {
                let pending = self.pending.entry(root.to_path_buf()).or_default();
                for change in changes {
                    let relative = change
                        .path
                        .strip_prefix(root)
                        .ok()
                        .map(Path::to_path_buf)
                        .or_else(|| {
                            std::fs::canonicalize(&change.path)
                                .ok()
                                .and_then(|canonical| {
                                    canonical.strip_prefix(root).ok().map(Path::to_path_buf)
                                })
                        });
                    if let Some(relative) = relative {
                        if let Some(normalized) = normalize_relative_path(&relative) {
                            pending.changed_paths.insert(normalized);
                        }
                    }
                }
            }
        }
    }

    pub fn execute_pending(&mut self, root: &Path, view: Arc<InMemoryView>) -> Result<(), String> {
        let Some(triggers) = self.roots.get_mut(root) else {
            self.pending.remove(root);
            return Ok(());
        };

        let pending = self.pending.remove(root).unwrap_or_default();
        if pending.changed_paths.is_empty() && !pending.dirty {
            return Ok(());
        }

        for entry in triggers.values_mut() {
            reap_finished_trigger(entry)?;
            let previous_since = entry.since.clone();
            if !pending.dirty
                && !pending.changed_paths.is_empty()
                && !trigger_might_match_paths(&entry.definition, &pending.changed_paths)
            {
                entry.since = query_clock_without_spawning(&view, &previous_since);
                continue;
            }
            let current_clock = run_trigger(root, &view, entry, &previous_since)?;
            entry.since = Some(current_clock);
        }
        Ok(())
    }

    pub fn remove(&mut self, root: &Path, name: &str) -> bool {
        let Some(triggers) = self.roots.get_mut(root) else {
            return false;
        };
        let deleted = triggers.remove(name).is_some();
        if triggers.is_empty() {
            self.roots.remove(root);
        }
        deleted
    }

    pub fn remove_root(&mut self, root: &Path) {
        self.roots.remove(root);
        self.pending.remove(root);
    }

    pub fn remove_roots<I>(&mut self, roots: I)
    where
        I: IntoIterator<Item = PathBuf>,
    {
        for root in roots {
            self.roots.remove(&root);
            self.pending.remove(&root);
        }
    }

    pub fn list(&self, root: &Path) -> Vec<Value> {
        self.roots
            .get(root)
            .map(|triggers| {
                triggers
                    .values()
                    .map(|entry| entry.definition.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn snapshot(&self) -> Vec<(PathBuf, Vec<Value>)> {
        self.roots
            .iter()
            .map(|(root, triggers)| {
                (
                    root.clone(),
                    triggers
                        .values()
                        .map(|entry| entry.definition.clone())
                        .collect::<Vec<Value>>(),
                )
            })
            .collect()
    }

    pub fn has_pending(&self, root: &Path) -> bool {
        self.pending
            .get(root)
            .is_some_and(|pending| pending.dirty || !pending.changed_paths.is_empty())
    }

    pub fn has_running(&self, root: &Path) -> bool {
        self.roots
            .get(root)
            .is_some_and(|triggers| triggers.values().any(|entry| entry.running.is_some()))
    }

    pub fn reap_finished(&mut self, root: &Path) -> Result<(), String> {
        let Some(triggers) = self.roots.get_mut(root) else {
            return Ok(());
        };
        for entry in triggers.values_mut() {
            reap_finished_trigger(entry)?;
        }
        Ok(())
    }
}

fn validate_trigger_definition(trigger: &Value) -> Result<(), String> {
    let Some(object) = trigger.as_object() else {
        return Err("invalid or missing name".to_string());
    };

    if object.get("name").and_then(Value::as_str).is_none() {
        return Err("invalid or missing name".to_string());
    }

    let Some(command) = object.get("command").and_then(Value::as_array) else {
        return Err("invalid command array".to_string());
    };
    if command.is_empty() || command.iter().any(|entry| !entry.is_string()) {
        return Err("invalid command array".to_string());
    }

    if let Some(stdin) = object.get("stdin") {
        if let Some(value) = stdin.as_str() {
            if value != "/dev/null" && value != "NAME_PER_LINE" {
                return Err(format!("invalid stdin value {value}"));
            }
        } else if !stdin.is_array() {
            return Err("invalid value for stdin".to_string());
        }
    }

    if let Some(max_files_stdin) = object.get("max_files_stdin").and_then(Value::as_i64) {
        if max_files_stdin < 0 {
            return Err("max_files_stdin must be >= 0".to_string());
        }
    }

    validate_redirect_prefix(object.get("stdout"), "stdout")?;
    validate_redirect_prefix(object.get("stderr"), "stderr")?;

    Ok(())
}

fn validate_redirect_prefix(value: Option<&Value>, label: &str) -> Result<(), String> {
    let Some(value) = value else {
        return Ok(());
    };
    let Some(path) = value.as_str() else {
        return Err(format!(
            "{label}: must be prefixed with either > or >>, got "
        ));
    };
    if path.starts_with(">>") || path.starts_with('>') {
        return Ok(());
    }
    Err(format!(
        "{label}: must be prefixed with either > or >>, got {path}"
    ))
}

fn trigger_might_match_paths(definition: &Value, changed_paths: &BTreeSet<String>) -> bool {
    let scoped_paths = scope_paths_by_relative_root(definition, changed_paths);
    if scoped_paths.is_empty() {
        return false;
    }
    let Some(expression) = definition.get("expression") else {
        return true;
    };
    expression_might_match(expression, &scoped_paths).unwrap_or(true)
}

fn scope_paths_by_relative_root(
    definition: &Value,
    changed_paths: &BTreeSet<String>,
) -> Vec<String> {
    let Some(relative_root) = definition.get("relative_root").and_then(Value::as_str) else {
        return changed_paths.iter().cloned().collect();
    };
    let Some(relative_root) = normalize_relative_path(Path::new(relative_root)) else {
        return Vec::new();
    };
    let prefix = format!("{relative_root}/");
    changed_paths
        .iter()
        .filter_map(|path| {
            if path == &relative_root {
                Some(String::new())
            } else {
                path.strip_prefix(&prefix).map(ToOwned::to_owned)
            }
        })
        .collect()
}

fn expression_might_match(expression: &Value, scoped_paths: &[String]) -> Option<bool> {
    let terms = expression.as_array()?;
    let op = terms.first()?.as_str()?;
    match op {
        "suffix" => {
            let suffix = terms.get(1)?.as_str()?;
            Some(
                scoped_paths
                    .iter()
                    .any(|path| path.rsplit_once('.').is_some_and(|(_, ext)| ext == suffix)),
            )
        }
        "match" => {
            let _needle = terms.get(1)?.as_str()?;
            // Conservative prefiltering: until we implement full Watchman match
            // semantics here, we must not suppress trigger execution.
            None
        }
        "anyof" => {
            let mut saw_unknown = false;
            for term in terms.iter().skip(1) {
                match expression_might_match(term, scoped_paths) {
                    Some(true) => return Some(true),
                    Some(false) => {}
                    None => saw_unknown = true,
                }
            }
            if saw_unknown { None } else { Some(false) }
        }
        "allof" => {
            let mut saw_unknown = false;
            for term in terms.iter().skip(1) {
                match expression_might_match(term, scoped_paths) {
                    Some(false) => return Some(false),
                    Some(true) => {}
                    None => saw_unknown = true,
                }
            }
            if saw_unknown { None } else { Some(true) }
        }
        _ => None,
    }
}

fn normalize_relative_path(path: &Path) -> Option<String> {
    let mut out = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part.to_string_lossy().to_string()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out.join("/"))
    }
}

fn run_trigger(
    root: &Path,
    view: &Arc<InMemoryView>,
    entry: &mut TriggerEntry,
    since: &Option<String>,
) -> Result<String, String> {
    let definition = &entry.definition;
    let name_query = build_trigger_query(definition, since, &[Value::String("name".to_string())]);
    let name_result =
        crate::query::execute_query(Arc::clone(view), &name_query, None, &[], None, false);
    let current_clock = name_result
        .get("clock")
        .and_then(Value::as_str)
        .ok_or_else(|| "trigger query did not return a clock".to_string())?
        .to_string();
    let files = extract_file_names(&name_result)?;
    if files.is_empty() {
        return Ok(current_clock);
    }

    if let Some(running) = entry.running.as_mut() {
        if running
            .child
            .try_wait()
            .map_err(|err| format!("failed to poll running trigger: {err}"))?
            .is_none()
        {
            let _ = running.child.kill();
            let _ = running.child.wait();
        }
        entry.running = None;
    }

    match spawn_trigger_command(root, definition, since, &current_clock, &files, view) {
        Ok(child) => entry.running = Some(RunningTrigger { child }),
        Err(err) => {
            let trigger_name = definition
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("<unknown>");
            eprintln!("trigger {root:?}:{trigger_name} failed: {err}");
        }
    }
    Ok(current_clock)
}

fn reap_finished_trigger(entry: &mut TriggerEntry) -> Result<(), String> {
    let Some(running) = entry.running.as_mut() else {
        return Ok(());
    };
    let Some(status) = running
        .child
        .try_wait()
        .map_err(|err| format!("failed to poll running trigger: {err}"))?
    else {
        return Ok(());
    };
    if !status.success() {
        let trigger_name = entry
            .definition
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("<unknown>");
        eprintln!(
            "trigger {:?}:{} failed with status {status}",
            "<root>", trigger_name
        );
    }
    entry.running = None;
    Ok(())
}

fn query_clock_without_spawning(
    view: &Arc<InMemoryView>,
    since: &Option<String>,
) -> Option<String> {
    let query = json!({
        "fields": ["name"],
    });
    let query = if let Some(since) = since {
        let mut query = query;
        query
            .as_object_mut()
            .unwrap()
            .insert("since".to_string(), Value::String(since.clone()));
        query
    } else {
        query
    };
    let result = crate::query::execute_query(Arc::clone(view), &query, None, &[], None, false);
    result
        .get("clock")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| since.clone())
}

fn build_trigger_query(definition: &Value, since: &Option<String>, fields: &[Value]) -> Value {
    let mut query = serde_json::Map::new();
    query.insert("fields".to_string(), Value::Array(fields.to_vec()));
    if let Some(since) = since {
        query.insert("since".to_string(), Value::String(since.clone()));
    }
    if let Some(relative_root) = definition.get("relative_root") {
        query.insert("relative_root".to_string(), relative_root.clone());
    }
    if let Some(expression) = definition.get("expression") {
        query.insert("expression".to_string(), expression.clone());
    }
    Value::Object(query)
}

fn extract_file_names(result: &Value) -> Result<Vec<String>, String> {
    let Some(files) = result.get("files").and_then(Value::as_array) else {
        return Err("trigger query did not return a files array".to_string());
    };
    files
        .iter()
        .map(|file| {
            file.as_str()
                .map(str::to_string)
                .ok_or_else(|| "trigger query returned a non-string file entry".to_string())
        })
        .collect()
}

fn spawn_trigger_command(
    root: &Path,
    definition: &Value,
    since: &Option<String>,
    current_clock: &str,
    files: &[String],
    view: &Arc<InMemoryView>,
) -> Result<Child, String> {
    let command = definition
        .get("command")
        .and_then(Value::as_array)
        .ok_or_else(|| "trigger definition must include a command array".to_string())?;
    let Some(program) = command.first().and_then(Value::as_str) else {
        return Err("trigger command must begin with a string program name".to_string());
    };

    let trigger_name = definition
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "trigger definition must include a string name".to_string())?;
    let max_files_stdin = definition
        .get("max_files_stdin")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if max_files_stdin < 0 {
        return Err("max_files_stdin must be >= 0".to_string());
    }
    let overflow = max_files_stdin > 0 && files.len() > max_files_stdin as usize;
    let stdin_files: Vec<String> = if max_files_stdin > 0 {
        files
            .iter()
            .take(max_files_stdin as usize)
            .cloned()
            .collect()
    } else {
        files.to_vec()
    };

    let mut child = Command::new(program);
    for arg in &command[1..] {
        let Some(arg) = arg.as_str() else {
            return Err("trigger command arguments must be strings".to_string());
        };
        child.arg(arg);
    }
    if definition
        .get("append_files")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        child.args(files);
    }

    child.env("WATCHMAN_ROOT", root);
    if let Ok(sock) = std::env::var("WATCHMAN_SOCK") {
        child.env("WATCHMAN_SOCK", sock);
    }
    child.env("WATCHMAN_TRIGGER", trigger_name);
    child.env("WATCHMAN_CLOCK", current_clock);
    if max_files_stdin > 0 {
        child.env(
            "WATCHMAN_FILES_OVERFLOW",
            if overflow { "true" } else { "false" },
        );
    } else {
        child.env_remove("WATCHMAN_FILES_OVERFLOW");
    }
    if let Some(since) = since {
        child.env("WATCHMAN_SINCE", since);
    } else {
        child.env_remove("WATCHMAN_SINCE");
    }
    if let Some(relative_root) = definition.get("relative_root").and_then(Value::as_str) {
        child.env("WATCHMAN_RELATIVE_ROOT", root.join(relative_root));
    }
    child.current_dir(resolve_working_dir(root, definition)?);

    if let Some(stdout) = definition.get("stdout") {
        child.stdout(open_redirect(stdout, "stdout")?);
    }
    if let Some(stderr) = definition.get("stderr") {
        child.stderr(open_redirect(stderr, "stderr")?);
    }

    let stdin_payload = build_stdin_payload(definition, &stdin_files, since, view)?;
    if let Some(payload) = stdin_payload {
        child.stdin(Stdio::piped());
        let mut child = child
            .spawn()
            .map_err(|err| format!("failed to spawn trigger command: {err}"))?;
        if let Some(mut handle) = child.stdin.take() {
            handle
                .write_all(&payload)
                .map_err(|err| format!("failed to write trigger stdin: {err}"))?;
        }
        Ok(child)
    } else {
        child.stdin(Stdio::null());
        child
            .spawn()
            .map_err(|err| format!("failed to spawn trigger command: {err}"))
    }
}

fn resolve_working_dir(root: &Path, definition: &Value) -> Result<PathBuf, String> {
    let base_dir =
        if let Some(relative_root) = definition.get("relative_root").and_then(Value::as_str) {
            root.join(relative_root)
        } else {
            root.to_path_buf()
        };
    let Some(chdir) = definition.get("chdir") else {
        return Ok(base_dir);
    };
    let Some(chdir) = chdir.as_str() else {
        return Err("trigger chdir must be a string".to_string());
    };
    let path = PathBuf::from(chdir);
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(base_dir.join(path))
    }
}

fn build_stdin_payload(
    definition: &Value,
    files: &[String],
    since: &Option<String>,
    view: &Arc<InMemoryView>,
) -> Result<Option<Vec<u8>>, String> {
    let stdin = definition.get("stdin");
    let Some(stdin) = stdin else {
        return Ok(None);
    };

    if stdin.as_str() == Some("/dev/null") {
        return Ok(None);
    }

    if stdin.as_str() == Some("NAME_PER_LINE") {
        let mut payload = Vec::new();
        for file in files {
            writeln!(&mut payload, "{file}")
                .map_err(|err| format!("failed to write trigger stdin: {err}"))?;
        }
        return Ok(Some(payload));
    }

    if let Some(fields) = stdin.as_array() {
        return render_structured_stdin(definition, fields, since, view).map(Some);
    }

    Err("unsupported trigger stdin configuration".to_string())
}

fn render_structured_stdin(
    definition: &Value,
    fields: &[Value],
    since: &Option<String>,
    view: &Arc<InMemoryView>,
) -> Result<Vec<u8>, String> {
    let query = build_trigger_query(definition, since, fields);
    let result = crate::query::execute_query(Arc::clone(view), &query, None, &[], None, false);
    let mut files = result
        .get("files")
        .cloned()
        .ok_or_else(|| "trigger query did not return stdin payload".to_string())?;
    let max_files_stdin = definition
        .get("max_files_stdin")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if max_files_stdin > 0 {
        let Some(files_array) = files.as_array_mut() else {
            return Err("trigger query returned a non-array stdin payload".to_string());
        };
        files_array.truncate(max_files_stdin as usize);
    }
    serde_json::to_vec(&files).map_err(|err| format!("failed to encode trigger stdin: {err}"))
}

fn open_redirect(value: &Value, label: &str) -> Result<Stdio, String> {
    let Some(path) = value.as_str() else {
        return Err(format!("trigger {label} must be a string"));
    };
    let (append, path) = if let Some(path) = path.strip_prefix(">>") {
        (true, path)
    } else if let Some(path) = path.strip_prefix('>') {
        (false, path)
    } else {
        return Err(format!("trigger {label} must start with > or >>"));
    };
    let mut file = OpenOptions::new();
    file.create(true).write(true);
    if append {
        file.append(true);
    } else {
        file.truncate(true);
    }
    file.open(path)
        .map(Stdio::from)
        .map_err(|err| format!("failed to open trigger {label} redirection: {err}"))
}
</file>

<file path="docs/testing.md">
# Testing

## Primary checks

The repository’s documented verification commands are:

```sh
mise exec -- cargo build --workspace
mise exec -- cargo test --workspace
mise exec -- cargo fmt --check
mise exec -- cargo clippy --workspace --all-targets -- -D warnings
```

Without `mise`:

```sh
cargo build --workspace
cargo test --workspace
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
```

CI runs workspace build/test on Linux, macOS, and Windows, then adds a
dedicated Ubuntu parity job for the ignored Rust-vs-upstream C++ smoke test.
The separate Unison job runs the helper and real `-repeat watch` acceptance in
both forced native and forced Watchman modes on Linux and macOS.

## What the tests cover

From the source tree, tests are concentrated around:

- daemon argument parsing and startup behavior,
- global/local configuration loading,
- root admission rules,
- client discovery and protocol behavior,
- CLI diagnostics such as `audit` and `diag`, including the non-Facebook
  `rage` redirect,
- and a parity smoke test against an upstream C++ Watchman binary.

## Practical tips

- Many tests mutate environment variables such as `WATCHMAN_SOCK` and `WATCHMAN_RUST_EXIT_AFTER_BIND`, so follow the existing locking patterns in test helpers when adding new env-sensitive tests.
- If a test depends on root discovery, create a `.watchmanconfig` file in the temp root.
- Helper protocol and native-notification coverage lives in
  `crates/unison-fsmonitor/tests`; its Watchman test creates an isolated daemon
  and marked runtime directory.
- To run real Unison acceptance locally, use
  `UNISON_BIN="$(command -v unison)" cargo test -p unison-fsmonitor --test unison_e2e -- --ignored --test-threads=1`.
  Set `UNISON_FSMONITOR_BACKEND=notify` or `watchman` to match either CI mode.
- If you are debugging a failing `audit`, remember that exit code `2` means the Watchman query failed, while `1` means the diff found filesystem differences.
- To run the parity smoke test locally, install an upstream `watchman` binary and run `WATCHMAN_CPP_BIN="$(command -v watchman)" cargo test -p watchman --test cpp_smoketest -- --ignored`.
</file>

<file path="crates/watchman/src/logging.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::fs::OpenOptions;
use std::io;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, RwLock};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LogLevel {
    Off,
    #[default]
    Err,
    Debug,
}

impl LogLevel {
    pub fn parse(label: &str) -> Option<Self> {
        match label {
            "off" => Some(Self::Off),
            "error" => Some(Self::Err),
            "debug" => Some(Self::Debug),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Err => "error",
            Self::Debug => "debug",
        }
    }

    pub fn from_startup_value(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Off),
            1 => Some(Self::Err),
            2 => Some(Self::Debug),
            _ => None,
        }
    }

    pub fn allows(self, level: Self) -> bool {
        match self {
            Self::Off => false,
            Self::Err => matches!(level, Self::Err),
            Self::Debug => true,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct LoggingState {
    log_path: Option<PathBuf>,
    level: LogLevel,
    verbose: bool,
}

pub fn initialize(log_path: Option<&Path>, level: LogLevel, verbose: bool) -> io::Result<()> {
    if let Some(path) = log_path {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        OpenOptions::new().create(true).append(true).open(path)?;
    }
    let mut state = state().write().expect("logging state lock poisoned");
    state.log_path = log_path.map(Path::to_path_buf);
    state.level = if verbose && log_path.is_none() {
        LogLevel::Debug
    } else {
        level
    };
    state.verbose = verbose;
    Ok(())
}

pub fn log_path() -> Option<PathBuf> {
    state()
        .read()
        .expect("logging state lock poisoned")
        .log_path
        .clone()
}

pub fn log_level() -> LogLevel {
    state().read().expect("logging state lock poisoned").level
}

pub fn set_log_level(level: LogLevel) {
    let mut state = state().write().expect("logging state lock poisoned");
    state.level = level;
}

pub fn is_verbose() -> bool {
    state().read().expect("logging state lock poisoned").verbose
}

pub fn write_log(level: LogLevel, text: &str) -> io::Result<()> {
    let (path, verbose, current_level) = {
        let state = state().read().expect("logging state lock poisoned");
        (state.log_path.clone(), state.verbose, state.level)
    };
    if !current_level.allows(level) {
        return Ok(());
    }
    let line = format!("[{}] {text}", level.as_str());
    if let Some(path) = path {
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        writeln!(file, "{line}")?;
    }
    if verbose {
        let mut stderr = stderr_lock().lock().expect("stderr lock poisoned");
        writeln!(stderr, "{line}")?;
    }
    Ok(())
}

pub fn reset_for_test() {
    let mut state = state().write().expect("logging state lock poisoned");
    state.log_path = None;
    state.level = LogLevel::Err;
    state.verbose = false;
}

fn state() -> &'static RwLock<LoggingState> {
    static STATE: OnceLock<RwLock<LoggingState>> = OnceLock::new();
    STATE.get_or_init(|| RwLock::new(LoggingState::default()))
}

fn stderr_lock() -> &'static Mutex<std::io::Stderr> {
    static STDERR_LOCK: OnceLock<Mutex<std::io::Stderr>> = OnceLock::new();
    STDERR_LOCK.get_or_init(|| Mutex::new(std::io::stderr()))
}
</file>

<file path="crates/watchman/Cargo.toml">
[package]
name = "watchman"
version = "0.1.0"
edition = "2021"
description = "Standalone Rust Watchman-compatible daemon, client API, and diagnostics CLI"
license = "MIT"
repository = "https://github.com/auron-labs/watchman-rs"
homepage = "https://github.com/auron-labs/watchman-rs"
documentation = "https://docs.rs/watchman"
readme = "../../README.md"
keywords = ["watchman", "filesystem", "daemon", "bser", "cli"]
categories = ["command-line-utilities", "filesystem", "api-bindings"]

[[bin]]
name = "watchman"
path = "src/main.rs"

[dependencies]
ahash = "0.8.11"
anyhow = "1.0"
bytes = { version = "1.9", features = ["serde"] }
duct = "0.13.6"
futures = { version = "0.3.13", features = ["async-await", "compat"] }
jwalk = "0.8.1"
serde = { version = "1.0", features = ["derive"] }
serde_json = "1.0"
serde_bser = { version = "0.4.0", path = "../serde_bser" }
watchman-client = { version = "0.1.0", path = "../watchman-client" }
structopt = "0.3.26"
sysinfo = "0.35.1"
tabular = "0.2.0"
thiserror = "2.0"
tokio = { version = "1.45", features = ["full", "test-util"] }
tokio-util = { version = "0.7", features = ["full"] }
notify = "8.2.0"
libc = "0.2"
pcre2 = "0.2"
sha1 = "0.10"

[target.'cfg(target_os = "linux")'.dependencies]
nix = { version = "0.30.1", features = ["dir", "event", "hostname", "inotify", "ioctl", "mman", "mount", "net", "poll", "ptrace", "reboot", "resource", "sched", "signal", "term", "time", "user", "zerocopy"] }

[target.'cfg(target_os = "macos")'.dependencies]
nix = { version = "0.30.1", features = ["dir", "event", "hostname", "inotify", "ioctl", "mman", "mount", "net", "poll", "ptrace", "reboot", "resource", "sched", "signal", "term", "time", "user", "zerocopy"] }

[target.'cfg(unix)'.dependencies]
nix = { version = "0.30.1", features = ["dir", "event", "hostname", "inotify", "ioctl", "mman", "mount", "net", "poll", "ptrace", "reboot", "resource", "sched", "signal", "term", "time", "user", "zerocopy"] }

[target.'cfg(windows)'.dependencies]
winapi = { version = "0.3", features = ["fileapi", "handleapi", "namedpipeapi", "winbase", "winuser"] }

[features]
default = []
fb = []

[dev-dependencies]
clap = { version = "4.5.7", features = ["derive"] }

[lints.rust]
unexpected_cfgs = { level = "warn", check-cfg = ["cfg(fbcode_build)"] }
</file>

<file path="docs/architecture.md">
# Architecture

## Workspace layout

The workspace in `Cargo.toml` contains four members:

- `crates/watchman` → `watchman`
- `crates/watchman-client` → `watchman_client`
- `crates/unison-fsmonitor` → `unison-fsmonitor`
- `crates/serde_bser` → `serde_bser`

## Runtime flow

### Daemon

`crates/watchman/src/main.rs` parses `Args`, then either:

- runs in the foreground with `run_foreground(...)`, or
- double-forks with `spawn_background(...)`.

The daemon:

- binds the resolved Unix socket path on Unix, defaulting to the runtime socket path when `--unix-listener-path` is omitted, or a named pipe on Windows;
- optionally writes logs, state, and PID files;
- restores persisted protocol state if a state file was supplied;
- serves client requests over the socket.

### Client

The `watchman-client` crate wraps the Watchman protocol in an async API:

- `Connector` handles discovery.
- `Client` sends requests and receives responses.
- `query_result_type!` and `fields::*` give typed query results.

### Diagnostics

`watchman` also includes diagnostic subcommands over the shared client and filesystem flows:

`unison-fsmonitor` remains a separate process because Unison discovers it by
executable name. It owns the V1 protocol state and stdout in one task, sharing
physical watches through logical-owner reference counts. It uses Watchman
subscriptions when selected, otherwise recursive native notifications.

- `audit` compares Watchman output with the filesystem.
- `diag` collects shareable health and failure summaries from a running Watchman
  installation without emitting raw local state.
- `rage` is retained only as a Facebook-build legacy entry point; other builds
  direct users to `diag`.

### BSER

`serde_bser` provides serialization and deserialization helpers used by both the daemon and client.

## Boundary notes

- The daemon protocol and configuration live primarily under `crates/watchman/src/`.
- The `watchman-client` crate can be embedded into other Rust applications; `watchman` temporarily re-exports it for compatibility.
- Release automation is separate from runtime behavior and is driven by `.github/workflows/release.yaml`, `release-please-config.json`, and `.goreleaser.yaml`.
</file>

<file path="docs/development.md">
# Development

## Local workflow

The workspace is pinned to stable Rust in `mise.toml`:

```toml
[tools]
rust = "stable"
```

Recommended build loop:

```sh
mise exec -- cargo build --workspace
mise exec -- cargo test --workspace
mise exec -- cargo fmt --check
mise exec -- cargo clippy --workspace --all-targets -- -D warnings
```

Without `mise`, run the same `cargo` commands directly.

## Repository layout

- `crates/watchman/` — daemon implementation and diagnostics CLI
- `crates/watchman-client/` — standalone Rust client API
- `crates/unison-fsmonitor/` — Unison V1 helper with Watchman and native backends
- `crates/serde_bser/` — BSER codec

## Release workflow

`release-please` tracks the workspace crates through the manifest config and uses the `cargo-workspace` plugin to keep local crate versions in sync when a dependency bump requires it.

Binary packaging builds both `watchman` and `unison-fsmonitor` for Linux
x86_64, macOS x86_64, and macOS arm64. Archives include both executables and
the license, and the Homebrew formula installs both. Windows is built and
tested in the workspace but has no release artifact yet.

`crates/serde_bser` gets its own `release-please` tag and GitHub release but is not published to crates.io by automation.

## Platform support

The transport, helper backend, CI, and artifact claims are intentionally
separate:

| Surface | Linux x86_64 | macOS x86_64/arm64 | Windows x86_64 |
| --- | --- | --- | --- |
| Daemon/client transport | Unix socket, CI tested | Unix socket, CI tested | Named pipe, CI tested |
| Native helper | CI tested | CI tested | Workspace tested |
| Watchman helper | CI + real-Unison tested | CI + real-Unison tested | Not acceptance-tested yet |
| Published archive | Yes | Yes | No |

Windows remains an explicitly non-release platform until helper Watchman and
real-Unison acceptance run there. No Windows archive is published in the
meantime.

## What is and is not documented

- The repository documents build, test, formatting, lint, and parity-check commands.
- The Rust-vs-upstream parity smoke test is intentionally isolated behind `--ignored` and has its own CI job because it requires an installed C++ Watchman binary.
- If you add a new developer workflow, update this folder and the relevant crate source so the docs stay grounded.
</file>

<file path="docs/api.md">
# API reference

## `watchman-client`

The `watchman-client` crate is the main Rust integration point for Watchman.
Use the import name `watchman_client`. The daemon crate temporarily re-exports
this API through `watchman` for existing callers, but new code should depend on
`watchman-client` directly.

### Key exports

Use `watchman_client::prelude::*` for the common entry points:

- `Connector`
- `Client`
- `ResolvedRoot`
- `CanonicalPath`
- `expr::*`
- `fields::*`
- `pdu::*`
- `query_result_type!`

`watchman_client::Value` re-exports `serde_bser::value::Value`.

### Connection discovery

`Connector::new()` initializes its endpoint from `WATCHMAN_SOCK` when present.
Without an endpoint it runs:

```sh
watchman --output-encoding bser-v2 get-sockname
```

Builder methods can override those defaults with:

- `Connector::watchman_cli_path(...)`
- `Connector::unix_domain_socket(...)`

The public transport uses Unix domain sockets on Unix and named pipes on Windows.

### Common `Client` methods

The crate exposes ergonomic wrappers around the main Watchman commands, including:

- `version()`
- `watch_list()`
- `state_enter()` / `state_leave()`
- `resolve_root()`
- `query()`
- `subscribe()`
- `glob()`
- `clock()`
- `get_config()`
- `register_trigger()` / `remove_trigger()` / `list_triggers()`
- `get_asserted_states()`

`resolve_root()` is the usual first step: it canonicalizes the path, asks Watchman to resolve the project root, and returns a `ResolvedRoot` containing the project root plus any relative path inside it.

### Typed query results

Use `query_result_type!` with the field types in `watchman_client::fields` to define typed query results. The crate documents fields such as `NameField`, `ModeAndPermissionsField`, `MTimeField`, `SizeField`, and `InodeNumberField`.

Example from the crate docs:

```rust
use watchman_client::prelude::*;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut client = Connector::new().connect().await?;
    let resolved = client.resolve_root(CanonicalPath::canonicalize(".")?).await?;
    let files = client.glob(&resolved, &["**/*.rs"]).await?;
    println!("files: {files:#?}");
    Ok(())
}
```

### PDU types

`watchman_client::pdu` contains request/response types such as:

- `GetSockNameResponse`
- `GetConfigResponse`
- `WatchProjectResponse`
- `QueryRequestCommon`
- `SubscribeRequest`
- `ClockRequest`
- `SyncTimeout`

## `serde_bser`

The `serde_bser` crate provides BSER support for serde-based code.

Public API from `crates/serde_bser/src/lib.rs`:

- `from_slice()`
- `from_reader()`
- `ser`
- `value`

## `unison-fsmonitor`

`unison-fsmonitor` is an executable protocol helper, rather than a Rust API
that applications should embed. It implements Unison's V1 stdin/stdout
filesystem-monitor protocol and keeps stdout protocol-only. Its library target
(`unison_fsmonitor`) exposes the typed codec, monitor state, backend trait,
and watch registry for tests and backend integrations.

Use `UNISON_FSMONITOR_BACKEND=auto` (default), `watchman`, or `notify` to
select the backend. `auto` chooses only once at the first watch and never
silently replaces the active backend.

## Notes

- `watchman` accepts `--named-pipe-path` on Unix for CLI compatibility and ignores it; Unix domain socket startup uses `--unix-listener-path` or the default per-user runtime socket path when omitted.
- The public API surface is larger than listed here; this page covers the entry points most useful for application integration.
</file>

<file path="docs/cli.md">
# CLI reference

The `watchman` binary carries the daemon entrypoint, diagnostic subcommands, and a compatibility request mode for direct Watchman socket commands.

## `watchman`

The binary in `crates/watchman/src/main.rs` exposes diagnostic subcommands in addition to daemon startup flags:

## `unison-fsmonitor`

The `unison-fsmonitor` binary takes no normal command-line arguments. Unison
finds it by executable name and sends V1 commands on stdin. Do not invoke it
through a shell wrapper that writes stdout: its stdout is reserved for
protocol replies, while all diagnostics use stderr.

- `diag`
- `audit`
- `rage`

It also accepts direct request-style invocations such as:

```sh
watchman --output-encoding bser get-sockname
watchman --server-encoding json --output-encoding bser-v2 get-sockname
watchman --no-spawn --output-encoding bser get-sockname
watchman --sockname=/tmp/watchman-rs.sock
watchman --pretty debug-status
watchman --pretty --no-pretty get-sockname
watchman --named-pipe-path \\\\.\\pipe\\watchman-test get-sockname
watchman --sockname=/tmp/watchman-rs.sock debug-get-subscriptions /path/to/repo
watchman -U /tmp/watchman-rs.sock get-sockname
printf '["get-sockname"]\n' | watchman -j --sockname=/tmp/watchman-rs.sock
printf '<bser request>' | watchman -j --sockname=/tmp/watchman-rs.sock
printf '["query","/path/to/repo",{"fields":["name"]}]\\n' | watchman -j --no-spawn
```

Daemon startup also supports upstream-style inherited-listener mode:

```sh
watchman --foreground --inetd --unix-listener-path=/tmp/watchman.sock
watchman -f -u /tmp/watchman.sock -o /tmp/watchman.log --log-level=0
```

## `watchman audit`

Defined in `crates/watchman/src/audit.rs`.

```sh
watchman audit /path/to/repo
```

### Flags

| Flag | Default | Meaning |
| --- | --- | --- |
| `--socket=PATH` | unset | Connect to this Unix socket instead of using `WATCHMAN_SOCK` or CLI discovery. |
| `--watchman-cli-path=PATH` | unset | Use this `watchman` binary for `get-sockname` fallback discovery. |
| `--settle_period=<ms>` | unset | Wait this many milliseconds for filesystem notifications to settle. |
| `--settle_timeout=<ms>` | unset | Fail if the settle period is not reached before this timeout. |
| `--sync_timeout=<secs>` | `120` | Seconds to wait for the Watchman query result. |

### Behavior

- Resolves the target root through `watchman_client::Connector` (re-exported by the daemon crate for compatibility).
- Connection precedence is `--socket`, then `WATCHMAN_SOCK`, then `watchman --output-encoding bser-v2 get-sockname`.
- Skips `.watchman-cookie-*` entries when comparing filesystem state.
- Prints a diff between Watchman results and the filesystem.

### Exit codes

- `0` — no differences were found.
- `1` — filesystem differences were found.
- `2` — the Watchman query failed, including timeout-style failures.

## `watchman diag`

Defined in `crates/watchman/src/diag.rs`.

```sh
watchman diag
```

Use `watchman diag` when collecting diagnostics to share with a support or
development team. It reports daemon discovery, client connection, watcher,
query, and failure summaries while withholding endpoint and repository paths,
configuration and environment values, command output, and state or log file
contents.

### Flags

| Flag | Default | Meaning |
| --- | --- | --- |
| `--socket=PATH` | unset | Connect to this Unix socket instead of using `WATCHMAN_SOCK` or CLI discovery. The path is not printed in the report. |
| `--watchman-cli-path=PATH` | unset | Use this `watchman` binary for `get-sockname` fallback discovery. The path is not printed in the report. |

## `watchman rage`

Defined in `crates/watchman/src/rage/mod.rs`.

```sh
watchman rage
```

### Flags

| Flag | Default | Meaning |
| --- | --- | --- |
| `--socket=PATH` | unset | Connect to this Unix socket instead of using `WATCHMAN_SOCK` or CLI discovery. |
| `--watchman-cli-path=PATH` | unset | Use this `watchman` binary for `get-sockname` fallback discovery. |

`rage` is a legacy diagnostic entry point for Facebook builds. In non-Facebook
builds it does not inspect local state; it prints a short redirect to
`watchman diag` instead. Use `watchman diag` for the supported shareable
diagnostic report in all builds.

## Notes

- If the first argument is not `audit`, `diag`, or `rage`, `watchman` falls back to the daemon startup parser in `crates/watchman/src/args.rs`.
- In compatibility request mode, the client resolves sockets in this order: `--sockname`, `WATCHMAN_SOCK`, published discovery file, then background auto-spawn unless `--no-spawn` is present.
- Invoking `watchman` with no command now follows the upstream null-command behavior: it connects to the daemon, spawning it if needed, and exits successfully without printing a response.
- The upstream short aliases `-U` / `-u` / `-o` / `-f` are accepted for compatibility alongside `--sockname`, `--unix-listener-path`, `--logfile`, and `--foreground`.
- `--log-level=0|1|2` is accepted for daemon startup compatibility and currently maps to `off`, `error`, and `debug`.
- `--named-pipe-path` is accepted as a compatibility flag on Unix and ignored by the current Unix-domain transport implementation.
- When `--sockname` or `--unix-listener-path` is supplied to a compatibility request and no daemon is reachable there, the CLI now also auto-spawns against that explicit socket path unless `--no-spawn` is present.
- When `--no-spawn` is set and no daemon is reachable, the CLI matches upstream by trying local client mode for the supported subset (`query`, `find`, `version`, `list-capabilities`, `get-sockname`) unless `--no-local` is also present.
- `--inetd` adopts an inherited listening socket on stdin instead of binding its own Unix listener, matching the upstream inherited-listener mode used by socket activation supervisors.
- `--output-encoding=bser` matches upstream CLI behavior and uses legacy BSER v1 framing.
- `--output-encoding=bser-v2` uses explicit BSER v2 framing.
- `--output-encoding=bser-v1` is rejected in compatibility request mode, matching the upstream CLI.
- `--server-encoding=json|bser|bser-v2` controls the CLI<->daemon wire format independently of stdout encoding.
- Positional compatibility request arguments stay stringly typed like upstream; use `-j` / `--json-command` for structured JSON payloads such as query objects.
- `-j` and `--json-command` accept a single JSON array or BSER request on stdin instead of parsing positional argv request arguments.
- BSER `-j` input preserves the incoming BSER framing version on stdout unless `--output-encoding` explicitly selects something else.
- `--no-pretty` is accepted and overrides `--pretty`, forcing compact JSON output.
</file>

<file path="docs/index.md">
# watchman-rs docs

`watchman-rs` is a Rust workspace for a Watchman-compatible daemon, Rust
client API, Unison filesystem-monitor helper, diagnostic subcommands, and a
BSER codec crate.

## What these docs cover

- How to build and run the workspace locally.
- How daemon startup, discovery, and configuration work.
- How the `watchman` CLI behaves.
- The main public APIs exposed by `watchman` and `serde_bser`.
- Common failure modes and how to diagnose them.

## Recommended reading order

1. [Getting started](getting-started.md)
2. [Configuration](configuration.md)
3. [Architecture](architecture.md)
4. [CLI reference](cli.md)
5. [API reference](api.md)
6. [Development](development.md)
7. [Testing](testing.md)
8. [Troubleshooting](troubleshooting.md)

## Project overview

The workspace contains four crates:

- `crates/watchman` → `watchman`, the daemon and diagnostics CLI.
- `crates/watchman-client` → `watchman_client`, the standalone Rust client API.
- `crates/unison-fsmonitor` → `unison-fsmonitor`, the Unison V1 helper.
- `crates/serde_bser` → BSER serialization/deserialization support.

The source of truth for behavior lives in the crate sources and workspace files, especially:

- `crates/watchman/src/*`
- `crates/watchman-client/src/*`
- `crates/serde_bser/src/*`
- `Cargo.toml`
- `mise.toml`

## Known limitations

- The repository documents `cargo build --workspace`, `cargo test --workspace`, `cargo fmt --check`, and `cargo clippy --workspace --all-targets -- -D warnings` as the primary verification commands.
- Upstream parity requires a separate ignored smoke test because it depends on an installed C++ Watchman binary.
- The daemon/client transport uses Unix domain sockets on Unix and named pipes on Windows; `--named-pipe-path` is accepted on Unix for CLI compatibility and ignored there.
</file>

<file path="crates/watchman-client/src/lib.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Rust client bindings for the Watchman filesystem watching service.
//!
//! Start with [`Connector`] and import [`prelude`] for typed query expressions,
//! result fields, protocol data units, and [`query_result_type!`]. The client
//! connects over Unix domain sockets on Unix and named pipes on Windows.
//!
//! ```
//! use serde::Deserialize;
//! use watchman_client::prelude::*;
//!
//! query_result_type! {
//!     struct FileTimes {
//!         name: NameField,
//!         mtime_ns: MTimeInNanosecondsField,
//!     }
//! }
//!
//! let expression = Expr::IMatch(MatchTerm {
//!     glob: "**/*.rs".into(),
//!     wholename: true,
//!     include_dot_files: false,
//!     no_escape: false,
//! });
//!
//! let _ = std::any::type_name::<FileTimes>();
//! let _ = expression;
//! ```

mod client;
mod transport;

#[cfg(windows)]
pub mod named_pipe;

pub mod expr;
pub mod fields;
pub mod pdu;

#[doc(hidden)]
pub mod test_support;

pub use client::{
    CanonicalPath, Client, ConnectionLost, Connector, Endpoint, Error, ResolvedRoot, Subscription,
    SubscriptionData, Value,
};

#[doc(hidden)]
pub const COMMAND_SHUTDOWN_SERVER: &str = "shutdown-server";

/// `use watchman_client::prelude::*` for convenient access to the typed query
/// API provided by this crate.
pub mod prelude {
    pub use crate::expr::*;
    pub use crate::fields::*;
    pub use crate::pdu::*;
    pub use crate::query_result_type;
    pub use crate::{CanonicalPath, Client, Connector, Endpoint, ResolvedRoot};
}
</file>

<file path="crates/watchman-client/Cargo.toml">
[package]
name = "watchman-client"
version = "0.1.0"
edition = "2021"
description = "Rust client bindings for the Watchman filesystem watching service"
license = "MIT"
repository = "https://github.com/auron-labs/watchman-rs"
homepage = "https://github.com/auron-labs/watchman-rs"
documentation = "https://docs.rs/watchman-client"
keywords = ["watchman", "filesystem", "bser", "api-bindings"]
categories = ["filesystem", "api-bindings"]

[dependencies]
anyhow = "1.0"
bytes = "1.9"
futures = { version = "0.3.13", features = ["async-await", "compat"] }
maplit = "1.0"
serde = { version = "1.0", features = ["derive"] }
serde_bser = { version = "0.4.0", path = "../serde_bser" }
thiserror = "2.0"
tokio = { version = "1.45", features = ["io-util", "net", "process", "rt", "sync"] }
tokio-util = { version = "0.7", features = ["codec", "io"] }

[target.'cfg(windows)'.dependencies]
winapi = { version = "0.3", features = ["fileapi", "handleapi", "winbase"] }

[dev-dependencies]
clap = { version = "4.5.7", features = ["derive"] }
serde_json = "1.0"
tokio = { version = "1.45", features = ["macros", "rt-multi-thread", "time"] }

[lints.rust]
unexpected_cfgs = { level = "warn", check-cfg = ["cfg(fbcode_build)"] }
</file>

<file path="docs/configuration.md">
# Configuration

## Configuration sources and precedence

### Daemon startup arguments

`watchman` parses these command-line arguments in `crates/watchman/src/args.rs`:

## `unison-fsmonitor`

`unison-fsmonitor` has no normal command-line flags because Unison starts it
and controls it over stdin/stdout. Its stdout is reserved for the V1 protocol;
set `RUST_LOG` only for diagnostics written to stderr.

| Variable | Values | Default | Meaning |
| --- | --- | --- | --- |
| `UNISON_FSMONITOR_BACKEND` | `auto`, `watchman`, `notify` | `auto` | Select or require a backend. |
| `UNISON_FSMONITOR_WATCHMAN` | executable path | unset | Watchman discovery executable. |
| `WATCHMAN_SOCK` | endpoint path | unset | Direct daemon endpoint. |
| `RUST_LOG` | tracing filter | `warn` | Send helper diagnostics to stderr. |

Selection is delayed until the first `START`: `auto` tries the endpoint,
explicit executable, sibling `watchman`, and then `PATH`; it uses recursive
native notifications only when that initial Watchman selection fails. An
active backend is never replaced at runtime.

The helper bounds a protocol line to 64 KiB, an individual decoded argument
to 16 KiB, its backend event queue to 256 events, and its pending-path set to
4,096 entries. Exceeding an event or pending-path limit schedules a whole
replica rescan rather than dropping a change. A lost Watchman connection marks
the replica dirty, retries after 100 ms, 500 ms, and 2 s, and exits with a V1
protocol error only if recovery is exhausted.

| Argument | Required | Purpose |
| --- | --- | --- |
| `--foreground` | no | Keep the daemon in the foreground instead of double-forking. |
| `--unix-listener-path=PATH` | no | Unix socket path the daemon binds to. If omitted, defaults to the per-user runtime socket path (see below). |
| `--logfile=PATH` | no | Write daemon logs to this file. |
| `--statefile=PATH` | no | Restore and persist optional protocol state from this file. Unreadable, corrupt, or unsupported state is skipped with a warning. |
| `--pidfile=PATH` | no | Write the daemon PID through a process lock file. |
| `--named-pipe-path=PATH` | no (no-op on Unix) | Windows named-pipe path. It is accepted on Unix for CLI compatibility and ignored by the Unix-domain transport. |

When `--unix-listener-path` is omitted for daemon startup, `watchman` binds the default per-user runtime socket path constructed by `default_socket_path()` in `crates/watchman/src/args.rs` and `crates/watchman/src/daemon.rs`: `$XDG_RUNTIME_DIR/watchman-<euid>.sock` (falling back to the system temp dir when `XDG_RUNTIME_DIR` is unset). An explicit `--unix-listener-path` or `--sockname` always wins over the default.

Persisted protocol state is a disposable, best-effort convenience state file. If it is unusable, the daemon starts without restoring it, and the file may be safely removed. It is not crash-durable and does not provide backups or transactional mutation rollback.

### Global and local Watchman config

Configuration is loaded by `crates/watchman/src/config.rs`:

1. System config: `WATCHMAN_CONFIG_FILE`, if set.
2. Otherwise the platform default path:
   - Unix: `/etc/watchman.json`
   - Windows: `C:/ProgramData/facebook/watchman.json`
3. If the system file is missing, Watchman tries a `.default` file next to it.
4. User config: `~/.watchman.json` (based on `HOME` on Unix or `USERPROFILE` on Windows) overlays the system config.
5. Per-root `.watchmanconfig` overlays global values for that root.

Config files must be valid JSON objects. If a file parses to anything else, startup fails with an error like `config <path> must be a JSON object`.

### Client discovery

`watchman_client::Connector::new()` in `crates/watchman-client/src/client.rs` uses `WATCHMAN_SOCK` first. If unset, it shells out to:

```sh
watchman --output-encoding bser-v2 get-sockname
```

`watchman audit` and `watchman diag` add per-command overrides:

- `--socket=PATH` overrides `WATCHMAN_SOCK`.
- `--watchman-cli-path=PATH` overrides the fallback CLI path without changing `PATH`.

### Test-only / support environment variables

| Variable | Where used | Effect |
| --- | --- | --- |
| `WATCHMAN_TROUBLE_URL` | `crates/watchman/src/poison.rs` | Overrides the help URL in poison-state messages. |
| `WATCHMAN_RUST_EXIT_AFTER_BIND` | `crates/watchman/src/daemon.rs` | Exits immediately after binding the socket. Used as a test hook. |

## Global config keys

### Root admission and filesystem policy

`crates/watchman/src/root.rs` consumes these keys:

| Key | Type | Default / fallback | Used for |
| --- | --- | --- | --- |
| `illegal_fstypes` | array of strings | unset | Reject roots on matching filesystem types. |
| `illegal_fstypes_advice` | string | `relocate the dir to an allowed filesystem type` | Extra text in the rejection message. |
| `enforce_root_files` | boolean | `false` | Require a root marker file before allowing a watch. |
| `root_files` | array of strings | `['.watchmanconfig', '.hg', '.git', '.svn']` | Marker files used to admit a root. |
| `root_restrict_files` | array of strings | legacy fallback | Same as `root_files`, but also forces enforcement. |

`root_files` and `root_restrict_files` are normalized so `.watchmanconfig` is always first.

### Housekeeping timers

`crates/watchman/src/root.rs` also reads these values, with legacy fallbacks:

| Key | Legacy key | Default |
| --- | --- | --- |
| `gc_age_seconds` | `gc_age` | `43200` |
| `gc_interval_seconds` | `gc_interval` | `86400` |
| `idle_reap_age_seconds` | `idle_reap_age` | `0` |

### Other config data surfaced to clients

`watchman_client::pdu::WatchmanConfig` currently models `ignore_dirs`, and `watchman audit` uses that list while diffing filesystem state.

## Validation and failure modes

- `load_optional_config_object()` rejects malformed JSON with `failed to parse ...`.
- Non-object config files fail with `config ... must be a JSON object`.
- Wrong value types fail with `Expected config value <name> to be <type>`.
- Root admission can fail when:
  - the root is on a filesystem listed in `illegal_fstypes`, or
  - `enforce_root_files` is enabled and none of the configured root markers are present.

## Examples

### Minimal global config

```json
{
  "ignore_dirs": ["node_modules"]
}
```

### Enforcing root markers

```json
{
  "enforce_root_files": true,
  "root_files": [".watchmanconfig", ".git"]
}
```

## Where settings are consumed

- `crates/watchman/src/config.rs` — load and merge config.
- `crates/watchman/src/root.rs` — root admission, GC timers, idle reaping.
- `crates/watchman/src/daemon.rs` — startup arguments and persisted state paths.
- `crates/watchman-client/src/client.rs` — platform transport discovery via `WATCHMAN_SOCK` or `watchman` CLI.
- `crates/watchman/src/audit.rs` — uses `ignore_dirs` while comparing Watchman state with the filesystem.
</file>

<file path="docs/troubleshooting.md">
# Troubleshooting

## The daemon cannot bind the socket

**Symptom:** Startup fails while binding the listener.

**Likely causes:**

- the parent directory of the socket path does not exist,
- the daemon cannot write to the target directory,
- an existing socket file is in the way.

When `--unix-listener-path` is omitted, the default path is `$XDG_RUNTIME_DIR/watchman-<euid>.sock` (or the system temp dir if `XDG_RUNTIME_DIR` is unset). Ensure that directory exists and is writable.

**Fix:** Use an existing writable directory, either by setting `XDG_RUNTIME_DIR` or by passing an explicit path:

```sh
watchman --foreground --unix-listener-path=/tmp/watchman-rs.sock
```

**Related code:** `crates/watchman/src/main.rs`, `crates/watchman/src/args.rs`, `crates/watchman/src/daemon.rs`.

## `watchman` subcommands connect to the wrong server

**Symptom:** CLI commands talk to an unexpected Watchman instance.

**Cause:** `watchman_client::Connector::new()` uses `WATCHMAN_SOCK` first; otherwise it shells out to `watchman --output-encoding bser-v2 get-sockname`. `audit` and `diag` also accept explicit `--socket` and `--watchman-cli-path` overrides.

**Fix:** Prefer the most specific override for your use case:

```sh
watchman audit --socket=/tmp/watchman-rs.sock /path/to/repo
watchman diag --watchman-cli-path=/path/to/watchman
WATCHMAN_SOCK=/tmp/watchman-rs.sock watchman audit /path/to/repo
```

## Unison cannot find `unison-fsmonitor`

Install the helper on every machine hosting a replica and put it beside
`unison` or on `PATH`. Unison may attempt a versioned name first, then falls
back to `unison-fsmonitor`.

For a missing Watchman daemon, leave `UNISON_FSMONITOR_BACKEND` at `auto` to
fall back before the first watch, or force native notifications with `notify`.
Forced `watchman` mode intentionally returns an error rather than silently
changing an active backend; set `UNISON_FSMONITOR_WATCHMAN=/path/to/watchman`
when discovery needs an explicit executable.

## Watchman recovery is exhausted

**Symptom:** Unison receives `ERROR backend%20error` after an established
Watchman-backed helper loses its daemon connection.

**Cause:** The helper does not silently switch a live watch to native
notifications. It first queues a conservative root rescan and retries the
same Watchman endpoint after 100 ms, 500 ms, and 2 s.

**Fix:** Restore the daemon and restart the helper/Unison invocation. To run
without a daemon, start a new invocation with
`UNISON_FSMONITOR_BACKEND=notify`; `auto` performs that fallback only before
the first watch is activated.

## Daemon flags cannot be mixed with subcommands

**Symptom:** `watchman audit ...` or `watchman diag ...` fails with `daemon flags cannot be combined with subcommands`.

**Cause:** `crates/watchman/src/args.rs` rejects invocations that combine daemon flags such as `--foreground` or `--unix-listener-path` with a subcommand.

**Fix:** Use one mode per invocation:

- daemon mode: `watchman --foreground` (or `watchman --foreground --unix-listener-path=/tmp/watchman-rs.sock`)
- command mode: `watchman audit /path/to/repo`

## Shareable diagnostics are unavailable

**Symptom:** `watchman diag` cannot complete one or more report sections.

**Cause:** The report keeps going when a daemon or diagnostic probe fails, but
some sections require a reachable service or the `watchman` executable for
discovery.

**Fix:** Start a compatible Watchman service and ensure `watchman` is on
`PATH`, or pass `--socket=PATH` and `--watchman-cli-path=PATH` explicitly.
Share the resulting `watchman diag` report rather than raw logs, state files,
configuration, environment values, command arguments, or local paths.

**Related code:** `crates/watchman/src/diag.rs`.

## Root resolution fails

**Symptom:** `audit` or root discovery cannot resolve the target directory.

**Likely causes:**

- the root is missing a marker file,
- global config requires root markers via `enforce_root_files`,
- the path is on a filesystem listed in `illegal_fstypes`.

**Fixes:**

- add a `.watchmanconfig` file to the root,
- adjust `root_files` / `root_restrict_files` / `enforce_root_files`,
- move the root to an allowed filesystem.

Recent protocol errors also mention the requested path, suggest `watch-project`, and list the configured root markers.

## Config file parsing errors

**Symptom:** Messages such as `failed to parse ...`, `config ... must be a JSON object`, or `Expected config value ...`.

**Cause:** The config loader only accepts JSON objects, and typed getters reject mismatched value types.

**Fix:** Validate the JSON structure and value types in the config file.

## Poisoned-state errors keep repeating

**Symptom:** Requests keep failing with the poison message.

**Cause:** The daemon has entered a non-recoverable state and will keep returning the same message until the underlying issue is fixed.

**Fix:** Resolve the underlying filesystem or daemon issue and restart if needed. If you need to point users at different support docs, set `WATCHMAN_TROUBLE_URL`.

## `watchman audit` exit codes are confusing

**Symptom:** The command exits non-zero.

**Meaning:**

- `1` — the filesystem and Watchman disagreed.
- `2` — the Watchman query failed or timed out.

**Related code:** `crates/watchman/src/audit.rs`.

## When source does not explain the failure

If a failure mode is not covered by the code or these docs, capture the output
of `watchman diag`. Do not attach raw configuration, environment values, logs,
state files, command arguments, or full local paths; the diagnostic report is
the supported shareable representation.
</file>

<file path="crates/watchman/src/args.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::ffi::OsString;
use std::path::PathBuf;

#[cfg(windows)]
use anyhow::Context;
use structopt::StructOpt;

use crate::audit::AuditCmd;
use crate::diag::DiagCmd;
use crate::rage::RageCmd;

pub const FOREGROUND: &str = "--foreground";
pub const FOREGROUND_SHORT: &str = "-f";
pub const INETD: &str = "--inetd";
pub const NO_SPAWN: &str = "--no-spawn";
pub const NO_LOCAL: &str = "--no-local";
pub const NO_SITE_SPAWNER: &str = "--no-site-spawner";
pub const NO_SITE_SPAWNER_SHORT: &str = "-S";
pub const SOCKNAME: &str = "--sockname";
pub const SOCKNAME_SHORT: &str = "-U";
pub const UNIX_LISTENER_PATH: &str = "--unix-listener-path";
pub const UNIX_LISTENER_PATH_SHORT: &str = "-u";
pub const NAMED_PIPE_PATH: &str = "--named-pipe-path";
pub const LOGFILE: &str = "--logfile";
pub const LOGFILE_SHORT: &str = "-o";
pub const STARTUP_LOG_LEVEL: &str = "--log-level";
pub const VERBOSE: &str = "--verbose";
pub const STATEFILE: &str = "--statefile";
pub const PIDFILE: &str = "--pidfile";
pub const NO_SAVE_STATE: &str = "--no-save-state";
pub const NO_SAVE_STATE_SHORT: &str = "-n";

const OUTPUT_ENCODING: &str = "--output-encoding";
const SERVER_ENCODING: &str = "--server-encoding";
const PRETTY: &str = "--pretty";
const NO_PRETTY: &str = "--no-pretty";
const PERSISTENT: &str = "--persistent";
const PERSISTENT_SHORT: &str = "-p";
const JSON_COMMAND: &str = "--json-command";
const JSON_COMMAND_SHORT: &str = "-j";

#[derive(Debug)]
pub enum Command {
    Audit(AuditCmd),
    Diag(DiagCmd),
    Rage(RageCmd),
}

#[derive(Debug)]
pub enum Invocation {
    Daemon(Args),
    Command(Command),
    Request(RequestCommand),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestOutputEncoding {
    Json,
    Bser,
    BserV2,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestServerEncoding {
    Json,
    Bser,
    BserV2,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RequestCommand {
    pub command: String,
    pub args: Vec<String>,
    pub json_stdin: bool,
    pub sockname: Option<PathBuf>,
    pub named_pipe_path: Option<PathBuf>,
    pub logfile: Option<PathBuf>,
    pub log_level: Option<crate::logging::LogLevel>,
    pub verbose: bool,
    pub statefile: Option<PathBuf>,
    pub no_save_state: bool,
    pub pidfile: Option<PathBuf>,
    pub no_site_spawner: bool,
    pub server_encoding: RequestServerEncoding,
    pub server_encoding_explicit: bool,
    pub output_encoding: RequestOutputEncoding,
    pub output_encoding_explicit: bool,
    pub pretty: bool,
    pub persistent: bool,
    pub no_spawn: bool,
    pub no_local: bool,
}

#[derive(StructOpt, Debug)]
#[structopt(about = "Watchman daemon and diagnostic commands")]
pub struct Cli {
    #[structopt(subcommand)]
    command: Option<CliCommand>,

    #[structopt(flatten)]
    daemon: DaemonArgs,
}

#[derive(StructOpt, Debug)]
enum CliCommand {
    #[structopt(name = "audit")]
    Audit(AuditCmd),
    #[structopt(name = "diag")]
    Diag(DiagCmd),
    #[structopt(name = "rage")]
    Rage(RageCmd),
}

#[derive(Clone, Debug, Default, StructOpt)]
struct DaemonArgs {
    #[structopt(short = "f", long = "foreground")]
    foreground: bool,

    #[structopt(long = "inetd")]
    inetd: bool,

    #[structopt(short = "S", long = "no-site-spawner")]
    no_site_spawner: bool,

    #[structopt(long = "no-spawn", hidden = true)]
    no_spawn: bool,

    #[structopt(short = "U", long = "sockname", parse(from_os_str))]
    sockname: Option<PathBuf>,

    #[structopt(short = "u", long = "unix-listener-path", parse(from_os_str))]
    unix_listener_path: Option<PathBuf>,

    #[structopt(long = "named-pipe-path", parse(from_os_str))]
    named_pipe_path: Option<PathBuf>,

    #[structopt(short = "o", long = "logfile", parse(from_os_str))]
    logfile: Option<PathBuf>,

    #[structopt(long = "log-level")]
    log_level: Option<u8>,

    #[structopt(long = "verbose")]
    verbose: bool,

    #[structopt(long = "statefile", parse(from_os_str))]
    statefile: Option<PathBuf>,

    #[structopt(short = "n", long = "no-save-state")]
    no_save_state: bool,

    #[structopt(long = "pidfile", parse(from_os_str))]
    pidfile: Option<PathBuf>,
}

impl Cli {
    pub fn from_iter_safe<I, T>(iter: I) -> Result<Self, structopt::clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        <Self as StructOpt>::from_iter_safe(iter)
    }

    pub fn into_invocation(self) -> anyhow::Result<Invocation> {
        match self.command {
            Some(command) => {
                if self.daemon.has_any() {
                    anyhow::bail!("daemon flags cannot be combined with subcommands");
                }

                Ok(Invocation::Command(match command {
                    CliCommand::Audit(cmd) => Command::Audit(cmd),
                    CliCommand::Diag(cmd) => Command::Diag(cmd),
                    CliCommand::Rage(cmd) => Command::Rage(cmd),
                }))
            }
            None => {
                if self.daemon.foreground || self.daemon.inetd {
                    Ok(Invocation::Daemon(self.daemon.try_into()?))
                } else {
                    Ok(Invocation::Request(self.daemon.into_null_request()?))
                }
            }
        }
    }
}

impl DaemonArgs {
    fn has_any(&self) -> bool {
        self.foreground
            || self.inetd
            || self.no_site_spawner
            || self.no_spawn
            || self.sockname.is_some()
            || self.unix_listener_path.is_some()
            || self.named_pipe_path.is_some()
            || self.logfile.is_some()
            || self.log_level.is_some()
            || self.verbose
            || self.statefile.is_some()
            || self.no_save_state
            || self.pidfile.is_some()
    }

    fn into_null_request(self) -> anyhow::Result<RequestCommand> {
        let sockname = match (self.sockname, self.unix_listener_path) {
            (Some(sockname), Some(unix_listener_path)) if sockname != unix_listener_path => {
                anyhow::bail!(
                    "--sockname and --unix-listener-path must point to the same path when both are provided"
                )
            }
            (Some(sockname), _) => Some(sockname),
            (None, unix_listener_path) => unix_listener_path,
        };

        Ok(RequestCommand {
            command: String::new(),
            args: Vec::new(),
            json_stdin: false,
            sockname,
            named_pipe_path: select_named_pipe_path(self.named_pipe_path)?,
            logfile: self.logfile,
            log_level: parse_startup_log_level(self.log_level)?,
            verbose: self.verbose,
            statefile: self.statefile,
            no_save_state: self.no_save_state,
            pidfile: self.pidfile,
            no_site_spawner: self.no_site_spawner,
            server_encoding: RequestServerEncoding::Bser,
            server_encoding_explicit: false,
            output_encoding: RequestOutputEncoding::Json,
            output_encoding_explicit: false,
            pretty: false,
            persistent: false,
            no_spawn: self.no_spawn,
            no_local: false,
        })
    }
}

impl TryFrom<DaemonArgs> for Args {
    type Error = anyhow::Error;

    fn try_from(args: DaemonArgs) -> Result<Self, Self::Error> {
        let unix_listener_path = match (args.sockname, args.unix_listener_path, args.inetd) {
            (Some(sockname), Some(unix_listener_path), _) if sockname != unix_listener_path => {
                anyhow::bail!(
                    "--sockname and --unix-listener-path must point to the same path when both are provided"
                )
            }
            (Some(sockname), _, _) => sockname,
            (_, Some(unix_listener_path), _) => unix_listener_path,
            (None, None, _) => default_socket_path(),
        };

        Ok(Self {
            foreground: args.foreground,
            inetd: args.inetd,
            no_site_spawner: args.no_site_spawner,
            unix_listener_path,
            named_pipe_path: select_named_pipe_path(args.named_pipe_path)?,
            logfile: args.logfile,
            log_level: parse_startup_log_level(args.log_level)?,
            verbose: args.verbose,
            statefile: args.statefile,
            no_save_state: args.no_save_state,
            pidfile: args.pidfile,
        })
    }
}

#[derive(Clone, Debug)]
pub struct Args {
    pub foreground: bool,
    pub inetd: bool,
    pub no_site_spawner: bool,
    pub unix_listener_path: PathBuf,
    pub named_pipe_path: Option<PathBuf>,
    pub logfile: Option<PathBuf>,
    pub log_level: Option<crate::logging::LogLevel>,
    pub verbose: bool,
    pub statefile: Option<PathBuf>,
    pub no_save_state: bool,
    pub pidfile: Option<PathBuf>,
}

impl Args {
    pub fn parse<I>(mut argv: I) -> anyhow::Result<Self>
    where
        I: Iterator<Item = String>,
    {
        let _bin = argv.next();
        let mut foreground = false;
        let mut inetd = false;
        let mut no_site_spawner = false;
        let mut no_spawn = false;
        let mut unix_listener_path = None;
        let mut named_pipe_path = None;
        let mut logfile = None;
        let mut log_level = None;
        let mut verbose = false;
        let mut statefile = None;
        let mut no_save_state = false;
        let mut pidfile = None;

        while let Some(arg) = argv.next() {
            if arg == FOREGROUND || arg == FOREGROUND_SHORT {
                foreground = true;
                continue;
            }
            if arg == INETD {
                inetd = true;
                continue;
            }
            if arg == NO_SITE_SPAWNER || arg == NO_SITE_SPAWNER_SHORT {
                no_site_spawner = true;
                continue;
            }
            if arg == NO_SPAWN {
                no_spawn = true;
                continue;
            }
            if arg == NO_SAVE_STATE || arg == NO_SAVE_STATE_SHORT {
                no_save_state = true;
                continue;
            }
            if arg == VERBOSE {
                verbose = true;
                continue;
            }
            if arg == UNIX_LISTENER_PATH || arg == UNIX_LISTENER_PATH_SHORT {
                let value = argv
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --unix-listener-path"))?;
                unix_listener_path = Some(PathBuf::from(value));
            } else if arg == SOCKNAME || arg == SOCKNAME_SHORT {
                let value = argv
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --sockname"))?;
                unix_listener_path = Some(PathBuf::from(value));
            } else if arg == NAMED_PIPE_PATH {
                let value = argv
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --named-pipe-path"))?;
                named_pipe_path = Some(PathBuf::from(value));
            } else if arg == LOGFILE || arg == LOGFILE_SHORT {
                let value = argv
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --logfile"))?;
                logfile = Some(PathBuf::from(value));
            } else if arg == STARTUP_LOG_LEVEL {
                let value = argv
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --log-level"))?;
                log_level = Some(parse_startup_log_level_value(&value)?);
            } else if arg == STATEFILE {
                let value = argv
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --statefile"))?;
                statefile = Some(PathBuf::from(value));
            } else if arg == PIDFILE {
                let value = argv
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --pidfile"))?;
                pidfile = Some(PathBuf::from(value));
            } else if let Some(v) = arg.strip_prefix("--unix-listener-path=") {
                unix_listener_path = Some(PathBuf::from(v));
            } else if let Some(v) = arg.strip_prefix("--sockname=") {
                unix_listener_path = Some(PathBuf::from(v));
            } else if let Some(v) = arg.strip_prefix("--named-pipe-path=") {
                named_pipe_path = Some(PathBuf::from(v));
            } else if let Some(v) = arg.strip_prefix("--logfile=") {
                logfile = Some(PathBuf::from(v));
            } else if let Some(v) = arg.strip_prefix("--log-level=") {
                log_level = Some(parse_startup_log_level_value(v)?);
            } else if let Some(v) = arg.strip_prefix("--statefile=") {
                statefile = Some(PathBuf::from(v));
            } else if let Some(v) = arg.strip_prefix("--pidfile=") {
                pidfile = Some(PathBuf::from(v));
            } else {
                anyhow::bail!("unrecognized argument: {arg}");
            }
        }

        let unix_listener_path = match (unix_listener_path, inetd) {
            (Some(unix_listener_path), _) => unix_listener_path,
            (None, _) => default_socket_path(),
        };
        let named_pipe_path = select_named_pipe_path(named_pipe_path)?;
        let _ = no_spawn;
        Ok(Self {
            foreground,
            inetd,
            no_site_spawner,
            unix_listener_path,
            named_pipe_path,
            logfile,
            log_level,
            verbose,
            statefile,
            no_save_state,
            pidfile,
        })
    }
}

pub fn parse_compat_invocation<I, T>(iter: I) -> Option<anyhow::Result<Invocation>>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString>,
{
    let argv = iter.into_iter().map(Into::into).collect::<Vec<_>>();
    if argv.len() <= 1 {
        return None;
    }

    let mut positionals = Vec::new();
    let mut saw_daemon_flag = false;
    let mut server_encoding = RequestServerEncoding::Bser;
    let mut server_encoding_explicit = false;
    let mut output_encoding = RequestOutputEncoding::Json;
    let mut output_encoding_explicit = false;
    let mut pretty = false;
    let mut persistent = false;
    let mut no_spawn = false;
    let mut no_local = false;
    let mut json_stdin = false;
    let mut sockname = None;
    let mut named_pipe_path = None;
    let mut logfile = None;
    let mut log_level = None;
    let mut verbose = false;
    let mut statefile = None;
    let mut no_save_state = false;
    let mut pidfile = None;
    let mut no_site_spawner = false;
    let mut index = 1;

    while index < argv.len() {
        let arg = argv[index].to_string_lossy().into_owned();

        if arg == PRETTY {
            pretty = true;
            index += 1;
            continue;
        }
        if arg == NO_PRETTY {
            pretty = false;
            index += 1;
            continue;
        }
        if arg == PERSISTENT || arg == PERSISTENT_SHORT {
            persistent = true;
            index += 1;
            continue;
        }
        if arg == NO_SPAWN {
            no_spawn = true;
            index += 1;
            continue;
        }
        if arg == NO_SITE_SPAWNER || arg == NO_SITE_SPAWNER_SHORT {
            no_site_spawner = true;
            index += 1;
            continue;
        }
        if arg == NO_LOCAL {
            no_local = true;
            index += 1;
            continue;
        }
        if arg == NO_SAVE_STATE || arg == NO_SAVE_STATE_SHORT {
            no_save_state = true;
            index += 1;
            continue;
        }
        if arg == JSON_COMMAND || arg == JSON_COMMAND_SHORT {
            json_stdin = true;
            index += 1;
            continue;
        }
        if arg == VERBOSE {
            verbose = true;
            index += 1;
            continue;
        }
        if arg == OUTPUT_ENCODING {
            let Some(value) = argv.get(index + 1) else {
                return Some(Err(anyhow::anyhow!("missing value for --output-encoding")));
            };
            match parse_output_encoding(&value.to_string_lossy()) {
                Ok(parsed) => {
                    output_encoding = parsed;
                    output_encoding_explicit = true;
                }
                Err(err) => return Some(Err(err)),
            }
            index += 2;
            continue;
        }
        if arg == SERVER_ENCODING {
            let Some(value) = argv.get(index + 1) else {
                return Some(Err(anyhow::anyhow!("missing value for --server-encoding")));
            };
            match parse_server_encoding(&value.to_string_lossy()) {
                Ok(parsed) => {
                    server_encoding = parsed;
                    server_encoding_explicit = true;
                }
                Err(err) => return Some(Err(err)),
            }
            index += 2;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--output-encoding=") {
            match parse_output_encoding(value) {
                Ok(parsed) => {
                    output_encoding = parsed;
                    output_encoding_explicit = true;
                }
                Err(err) => return Some(Err(err)),
            }
            index += 1;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--server-encoding=") {
            match parse_server_encoding(value) {
                Ok(parsed) => {
                    server_encoding = parsed;
                    server_encoding_explicit = true;
                }
                Err(err) => return Some(Err(err)),
            }
            index += 1;
            continue;
        }
        if arg == SOCKNAME || arg == SOCKNAME_SHORT {
            let Some(value) = argv.get(index + 1) else {
                return Some(Err(anyhow::anyhow!("missing value for --sockname")));
            };
            sockname = Some(PathBuf::from(value));
            index += 2;
            continue;
        }
        if arg == NAMED_PIPE_PATH {
            let Some(value) = argv.get(index + 1) else {
                return Some(Err(anyhow::anyhow!("missing value for --named-pipe-path")));
            };
            named_pipe_path = Some(PathBuf::from(value));
            index += 2;
            continue;
        }
        if arg == UNIX_LISTENER_PATH || arg == UNIX_LISTENER_PATH_SHORT {
            let Some(value) = argv.get(index + 1) else {
                return Some(Err(anyhow::anyhow!(
                    "missing value for --unix-listener-path"
                )));
            };
            sockname = Some(PathBuf::from(value));
            index += 2;
            continue;
        }
        if arg == LOGFILE || arg == LOGFILE_SHORT {
            let Some(value) = argv.get(index + 1) else {
                return Some(Err(anyhow::anyhow!("missing value for --logfile")));
            };
            logfile = Some(PathBuf::from(value));
            index += 2;
            continue;
        }
        if arg == STARTUP_LOG_LEVEL {
            let Some(value) = argv.get(index + 1) else {
                return Some(Err(anyhow::anyhow!("missing value for --log-level")));
            };
            match parse_startup_log_level_value(&value.to_string_lossy()) {
                Ok(parsed) => log_level = Some(parsed),
                Err(err) => return Some(Err(err)),
            }
            index += 2;
            continue;
        }
        if arg == STATEFILE {
            let Some(value) = argv.get(index + 1) else {
                return Some(Err(anyhow::anyhow!("missing value for --statefile")));
            };
            statefile = Some(PathBuf::from(value));
            index += 2;
            continue;
        }
        if arg == PIDFILE {
            let Some(value) = argv.get(index + 1) else {
                return Some(Err(anyhow::anyhow!("missing value for --pidfile")));
            };
            pidfile = Some(PathBuf::from(value));
            index += 2;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--sockname=") {
            sockname = Some(PathBuf::from(value));
            index += 1;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--named-pipe-path=") {
            named_pipe_path = Some(PathBuf::from(value));
            index += 1;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--unix-listener-path=") {
            sockname = Some(PathBuf::from(value));
            index += 1;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--logfile=") {
            logfile = Some(PathBuf::from(value));
            index += 1;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--log-level=") {
            match parse_startup_log_level_value(value) {
                Ok(parsed) => log_level = Some(parsed),
                Err(err) => return Some(Err(err)),
            }
            index += 1;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--statefile=") {
            statefile = Some(PathBuf::from(value));
            index += 1;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--pidfile=") {
            pidfile = Some(PathBuf::from(value));
            index += 1;
            continue;
        }

        let daemon_flag_value_arg = match arg.as_str() {
            FOREGROUND | FOREGROUND_SHORT | INETD | NO_SITE_SPAWNER | NO_SITE_SPAWNER_SHORT => {
                Some(0)
            }
            VERBOSE => Some(0),
            UNIX_LISTENER_PATH
            | UNIX_LISTENER_PATH_SHORT
            | SOCKNAME
            | SOCKNAME_SHORT
            | NAMED_PIPE_PATH
            | LOGFILE
            | LOGFILE_SHORT
            | STARTUP_LOG_LEVEL
            | STATEFILE
            | PIDFILE => Some(1),
            _ if arg.starts_with("--unix-listener-path=")
                || arg.starts_with("--sockname=")
                || arg.starts_with("--named-pipe-path=")
                || arg.starts_with("--logfile=")
                || arg.starts_with("--log-level=")
                || arg.starts_with("--statefile=")
                || arg.starts_with("--pidfile=") =>
            {
                Some(0)
            }
            _ => None,
        };
        if let Some(extra_args) = daemon_flag_value_arg {
            saw_daemon_flag = true;
            if index + extra_args >= argv.len() {
                return Some(Err(anyhow::anyhow!("missing value for {arg}")));
            }
            index += 1 + extra_args;
            continue;
        }

        if arg.starts_with('-') && !saw_daemon_flag {
            return None;
        }

        positionals.push(arg);
        index += 1;
    }

    let named_pipe_path = match select_named_pipe_path(named_pipe_path) {
        Ok(path) => path,
        Err(err) => return Some(Err(err)),
    };

    if saw_daemon_flag {
        if !positionals.is_empty() {
            return Some(Err(anyhow::anyhow!(
                "daemon flags cannot be combined with command requests"
            )));
        }

        let daemon_argv = argv
            .into_iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        return Some(Args::parse(daemon_argv.into_iter()).map(Invocation::Daemon));
    }

    if positionals.is_empty() {
        if json_stdin {
            if pretty && output_encoding != RequestOutputEncoding::Json {
                return Some(Err(anyhow::anyhow!(
                    "--pretty cannot be combined with non-JSON output encoding"
                )));
            }
            return Some(Ok(Invocation::Request(RequestCommand {
                command: String::new(),
                args: Vec::new(),
                json_stdin: true,
                sockname,
                named_pipe_path,
                logfile,
                log_level,
                verbose,
                statefile,
                no_save_state,
                pidfile,
                no_site_spawner,
                server_encoding,
                server_encoding_explicit,
                output_encoding,
                output_encoding_explicit,
                pretty,
                persistent,
                no_spawn,
                no_local,
            })));
        }
        return Some(Ok(Invocation::Request(RequestCommand {
            command: String::new(),
            args: Vec::new(),
            json_stdin: false,
            sockname,
            named_pipe_path,
            logfile,
            log_level,
            verbose,
            statefile,
            no_save_state,
            pidfile,
            no_site_spawner,
            server_encoding,
            server_encoding_explicit,
            output_encoding,
            output_encoding_explicit,
            pretty,
            persistent,
            no_spawn,
            no_local,
        })));
    }
    if matches!(positionals[0].as_str(), "audit" | "rage") {
        return None;
    }
    if json_stdin {
        return Some(Err(anyhow::anyhow!(
            "--json-command cannot be combined with positional request arguments"
        )));
    }
    if pretty && output_encoding != RequestOutputEncoding::Json {
        return Some(Err(anyhow::anyhow!(
            "--pretty cannot be combined with non-JSON output encoding"
        )));
    }

    Some(Ok(Invocation::Request(RequestCommand {
        command: positionals[0].clone(),
        args: positionals[1..].to_vec(),
        json_stdin: false,
        sockname,
        named_pipe_path,
        logfile,
        log_level,
        verbose,
        statefile,
        no_save_state,
        pidfile,
        no_site_spawner,
        server_encoding,
        server_encoding_explicit,
        output_encoding,
        output_encoding_explicit,
        pretty,
        persistent,
        no_spawn,
        no_local,
    })))
}

fn parse_output_encoding(value: &str) -> anyhow::Result<RequestOutputEncoding> {
    match value {
        "json" => Ok(RequestOutputEncoding::Json),
        "bser" => Ok(RequestOutputEncoding::Bser),
        "bser-v2" => Ok(RequestOutputEncoding::BserV2),
        _ => anyhow::bail!("Invalid encoding '{value}', use one of json, bser or bser-v2"),
    }
}

fn parse_server_encoding(value: &str) -> anyhow::Result<RequestServerEncoding> {
    match value {
        "json" => Ok(RequestServerEncoding::Json),
        "bser" => Ok(RequestServerEncoding::Bser),
        "bser-v2" => Ok(RequestServerEncoding::BserV2),
        _ => anyhow::bail!("Invalid encoding '{value}', use one of json, bser or bser-v2"),
    }
}

fn parse_startup_log_level(value: Option<u8>) -> anyhow::Result<Option<crate::logging::LogLevel>> {
    match value {
        Some(value) => crate::logging::LogLevel::from_startup_value(value)
            .map(Some)
            .ok_or_else(|| anyhow::anyhow!("invalid value for --log-level; use one of 0, 1 or 2")),
        None => Ok(None),
    }
}

fn parse_startup_log_level_value(value: &str) -> anyhow::Result<crate::logging::LogLevel> {
    let parsed = value
        .parse::<u8>()
        .map_err(|_| anyhow::anyhow!("invalid value for --log-level; use one of 0, 1 or 2"))?;
    crate::logging::LogLevel::from_startup_value(parsed)
        .ok_or_else(|| anyhow::anyhow!("invalid value for --log-level; use one of 0, 1 or 2"))
}

#[cfg(unix)]
fn default_socket_path() -> PathBuf {
    let runtime_dir = if let Some(path) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) {
        path.join("watchman")
    } else {
        std::env::temp_dir().join(format!("watchman-{}", unsafe { libc::geteuid() }))
    };

    runtime_dir.join(format!("watchman-{}.sock", unsafe { libc::geteuid() }))
}

#[cfg(not(unix))]
fn default_socket_path() -> PathBuf {
    PathBuf::new()
}

fn select_named_pipe_path(named_pipe_path: Option<PathBuf>) -> anyhow::Result<Option<PathBuf>> {
    #[cfg(windows)]
    {
        // Match upstream Watchman: every Windows user gets a stable default pipe,
        // so requests and daemon startup work without --named-pipe-path.
        Ok(Some(match named_pipe_path {
            Some(path) => path,
            None => default_named_pipe_path()?,
        }))
    }

    #[cfg(not(windows))]
    {
        Ok(named_pipe_path)
    }
}

#[cfg(windows)]
pub fn default_named_pipe_path() -> anyhow::Result<PathBuf> {
    use winapi::shared::minwindef::DWORD;
    use winapi::um::winbase::GetUserNameW;

    // GetUserNameW returns the local account name, unlike USERNAME which can
    // contain a domain-qualified value. This is the identity upstream uses.
    let mut username = [0_u16; 256];
    let mut length = username.len() as DWORD;
    // SAFETY: `username` is writable for `length` UTF-16 code units, and
    // `length` points to valid initialized storage as required by GetUserNameW.
    let success = unsafe { GetUserNameW(username.as_mut_ptr(), &mut length) };
    if success == 0 || length == 0 {
        return Err(std::io::Error::last_os_error()).context("getting the Windows user name");
    }

    let username = String::from_utf16(&username[..length as usize - 1])
        .context("decoding the Windows user name")?;
    Ok(PathBuf::from(format!(r"\\.\pipe\watchman-{username}")))
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::PathBuf;
    use std::sync::{Mutex, OnceLock};

    use super::Args;
    use super::Cli;
    use super::Command;
    use super::Invocation;
    use super::RequestOutputEncoding;
    use super::RequestServerEncoding;
    use super::parse_compat_invocation;

    #[test]
    fn parse_rejects_unknown_arguments() {
        let err = Args::parse(
            [
                "watchman",
                "--unix-listener-path=/tmp/watchman.sock",
                "--bogus",
            ]
            .into_iter()
            .map(str::to_string),
        )
        .expect_err("unknown args should fail fast");

        assert!(err.to_string().contains("unrecognized argument: --bogus"));
    }

    #[test]
    fn parse_accepts_known_daemon_arguments() {
        let args = Args::parse(
            [
                "watchman",
                "--foreground",
                "--no-spawn",
                "--unix-listener-path=/tmp/watchman.sock",
                "--logfile=/tmp/watchman.log",
            ]
            .into_iter()
            .map(str::to_string),
        )
        .expect("known daemon args should parse");

        assert!(args.foreground);
        assert_eq!(args.unix_listener_path, PathBuf::from("/tmp/watchman.sock"));
        assert_eq!(args.logfile, Some(PathBuf::from("/tmp/watchman.log")));
    }

    #[test]
    fn parse_accepts_upstream_short_daemon_aliases() {
        let args = Args::parse(
            [
                "watchman",
                "-f",
                "-u",
                "/tmp/watchman.sock",
                "-o",
                "/tmp/watchman.log",
            ]
            .into_iter()
            .map(str::to_string),
        )
        .expect("short daemon aliases should parse");

        assert!(args.foreground);
        assert_eq!(args.unix_listener_path, PathBuf::from("/tmp/watchman.sock"));
        assert_eq!(args.logfile, Some(PathBuf::from("/tmp/watchman.log")));
    }

    #[test]
    fn parse_accepts_inetd_daemon_argument() {
        let args = Args::parse(
            [
                "watchman",
                "--foreground",
                "--inetd",
                "--unix-listener-path=/tmp/watchman.sock",
            ]
            .into_iter()
            .map(str::to_string),
        )
        .expect("inetd daemon args should parse");

        assert!(args.foreground);
        assert!(args.inetd);
        assert_eq!(args.unix_listener_path, PathBuf::from("/tmp/watchman.sock"));
    }

    #[test]
    fn parse_accepts_no_site_spawner_daemon_argument() {
        let args = Args::parse(
            [
                "watchman",
                "--foreground",
                "-S",
                "--unix-listener-path=/tmp/watchman.sock",
            ]
            .into_iter()
            .map(str::to_string),
        )
        .expect("no-site-spawner daemon args should parse");

        assert!(args.foreground);
        assert!(args.no_site_spawner);
        assert_eq!(args.unix_listener_path, PathBuf::from("/tmp/watchman.sock"));
    }

    #[test]
    fn parse_accepts_no_save_state_flag_and_short_alias() {
        let long = Args::parse(
            [
                "watchman",
                "--foreground",
                "--unix-listener-path=/tmp/watchman.sock",
                "--no-save-state",
            ]
            .into_iter()
            .map(str::to_string),
        )
        .expect("long no-save-state flag should parse");
        assert!(long.no_save_state);

        let short = Args::parse(
            ["watchman", "-n", "--unix-listener-path=/tmp/watchman.sock"]
                .into_iter()
                .map(str::to_string),
        )
        .expect("short no-save-state flag should parse");
        assert!(short.no_save_state);
    }

    #[test]
    fn parse_accepts_sockname_alias() {
        let args = Args::parse(
            ["watchman", "--foreground", "--sockname=/tmp/watchman.sock"]
                .into_iter()
                .map(str::to_string),
        )
        .expect("sockname alias should parse");

        assert!(args.foreground);
        assert_eq!(args.unix_listener_path, PathBuf::from("/tmp/watchman.sock"));
    }

    #[test]
    fn parse_accepts_split_style_sockname_alias_and_value_flags() {
        let args = Args::parse(
            [
                "watchman",
                "--foreground",
                "--sockname",
                "/tmp/watchman.sock",
                "--logfile",
                "/tmp/watchman.log",
            ]
            .into_iter()
            .map(str::to_string),
        )
        .expect("split-style daemon flags should parse");

        assert!(args.foreground);
        assert_eq!(args.unix_listener_path, PathBuf::from("/tmp/watchman.sock"));
        assert_eq!(args.logfile, Some(PathBuf::from("/tmp/watchman.log")));
    }

    #[test]
    fn parse_accepts_startup_log_level() {
        let args = Args::parse(
            [
                "watchman",
                "--foreground",
                "--unix-listener-path=/tmp/watchman.sock",
                "--log-level=2",
            ]
            .into_iter()
            .map(str::to_string),
        )
        .expect("startup log level should parse");

        assert_eq!(args.log_level, Some(crate::logging::LogLevel::Debug));
    }

    #[test]
    fn cli_parses_daemon_flags_without_subcommand() {
        let cli = Cli::from_iter_safe([
            "watchman",
            "--foreground",
            "--no-spawn",
            "--unix-listener-path",
            "/tmp/watchman.sock",
        ])
        .expect("daemon flags should parse");

        let Invocation::Daemon(args) = cli
            .into_invocation()
            .expect("daemon invocation should work")
        else {
            panic!("expected daemon invocation");
        };

        assert!(args.foreground);
        assert_eq!(args.unix_listener_path, PathBuf::from("/tmp/watchman.sock"));
    }

    #[test]
    fn cli_without_command_defaults_to_null_request() {
        let cli = Cli::from_iter_safe(["watchman"]).expect("empty cli should parse");

        let Invocation::Request(request) = cli
            .into_invocation()
            .expect("empty cli should become a null request")
        else {
            panic!("expected request invocation");
        };

        assert!(request.command.is_empty());
        assert!(request.args.is_empty());
    }

    #[test]
    fn cli_parses_sockname_alias_without_fallback() {
        let cli = Cli::from_iter_safe([
            "watchman",
            "--foreground",
            "--sockname",
            "/tmp/watchman.sock",
            "--logfile",
            "/tmp/watchman.log",
        ])
        .expect("sockname alias should parse through the primary CLI parser");

        let Invocation::Daemon(args) = cli
            .into_invocation()
            .expect("daemon invocation should work")
        else {
            panic!("expected daemon invocation");
        };

        assert!(args.foreground);
        assert_eq!(args.unix_listener_path, PathBuf::from("/tmp/watchman.sock"));
        assert_eq!(args.logfile, Some(PathBuf::from("/tmp/watchman.log")));
    }

    #[test]
    fn cli_parses_bare_sockname_alias_as_null_request() {
        let cli = Cli::from_iter_safe(["watchman", "--sockname", "/tmp/watchman.sock"])
            .expect("sockname-only cli should parse");

        let Invocation::Request(request) = cli
            .into_invocation()
            .expect("sockname-only cli should become a null request")
        else {
            panic!("expected request invocation");
        };

        assert!(request.command.is_empty());
        assert_eq!(request.sockname, Some(PathBuf::from("/tmp/watchman.sock")));
    }

    #[test]
    fn cli_parses_upstream_short_daemon_aliases_without_fallback() {
        let cli = Cli::from_iter_safe([
            "watchman",
            "-f",
            "-u",
            "/tmp/watchman.sock",
            "-o",
            "/tmp/watchman.log",
        ])
        .expect("short daemon aliases should parse through the primary CLI parser");

        let Invocation::Daemon(args) = cli
            .into_invocation()
            .expect("daemon invocation should work")
        else {
            panic!("expected daemon invocation");
        };

        assert!(args.foreground);
        assert_eq!(args.unix_listener_path, PathBuf::from("/tmp/watchman.sock"));
        assert_eq!(args.logfile, Some(PathBuf::from("/tmp/watchman.log")));
    }

    #[test]
    fn cli_parses_audit_subcommand() {
        let cli = Cli::from_iter_safe(["watchman", "audit", "/tmp/repo"])
            .expect("audit subcommand should parse");

        let Invocation::Command(Command::Audit(_)) =
            cli.into_invocation().expect("audit invocation should work")
        else {
            panic!("expected audit command invocation");
        };
    }

    #[test]
    fn cli_parses_diag_subcommand() {
        let cli = Cli::from_iter_safe(["watchman", "diag"]).expect("diag subcommand should parse");

        let Invocation::Command(Command::Diag(_)) =
            cli.into_invocation().expect("diag invocation should work")
        else {
            panic!("expected diag command invocation");
        };
    }

    #[test]
    fn cli_parses_diag_subcommand_overrides() {
        let cli = Cli::from_iter_safe([
            "watchman",
            "diag",
            "--socket",
            "/tmp/watchman.sock",
            "--watchman-cli-path",
            "/tmp/watchman-cli",
        ])
        .expect("diag overrides should parse");

        let Invocation::Command(Command::Diag(cmd)) =
            cli.into_invocation().expect("diag invocation should work")
        else {
            panic!("expected diag command invocation");
        };

        assert_eq!(
            cmd.socket_override(),
            Some(PathBuf::from("/tmp/watchman.sock")).as_deref()
        );
        assert_eq!(
            cmd.watchman_cli_path_override(),
            Some(PathBuf::from("/tmp/watchman-cli")).as_deref()
        );
    }

    #[test]
    fn cli_recognizes_diag_help() {
        let err = Cli::from_iter_safe(["watchman", "diag", "--help"])
            .expect_err("diag help should be recognized");

        assert!(err.to_string().contains("watchman diag"));
    }

    #[test]
    fn cli_rejects_mixing_subcommands_and_daemon_flags() {
        let err = Cli::from_iter_safe(["watchman", "audit", "/tmp/repo", "--foreground"])
            .expect_err("subcommands should not accept daemon flags");

        assert!(
            err.to_string().contains("--foreground")
                || err
                    .to_string()
                    .contains("daemon flags cannot be combined with subcommands")
        );
    }

    #[test]
    fn parse_accepts_named_pipe_path_for_compatibility() {
        let args = Args::parse(
            [
                "watchman",
                "--unix-listener-path=/tmp/watchman.sock",
                "--named-pipe-path=\\\\.\\pipe\\watchman",
            ]
            .into_iter()
            .map(str::to_string),
        )
        .expect("named pipe path should be accepted for compatibility");

        assert_eq!(
            args.named_pipe_path,
            Some(PathBuf::from("\\\\.\\pipe\\watchman"))
        );
    }

    #[cfg(windows)]
    #[test]
    fn parse_preserves_explicit_named_pipe_path_on_windows() {
        let args = Args::parse(
            [
                "watchman",
                "--foreground",
                r"--named-pipe-path=\\.\pipe\watchman-explicit-test",
            ]
            .into_iter()
            .map(str::to_string),
        )
        .expect("explicit named pipe path should be accepted");

        assert_eq!(
            args.named_pipe_path,
            Some(PathBuf::from(r"\\.\pipe\watchman-explicit-test"))
        );
    }

    #[test]
    fn compat_parser_recognizes_request_mode() {
        let Some(Ok(Invocation::Request(request))) =
            parse_compat_invocation(["watchman", "--output-encoding", "bser-v2", "get-sockname"])
        else {
            panic!("expected request invocation");
        };

        assert_eq!(request.command, "get-sockname");
        assert_eq!(request.server_encoding, RequestServerEncoding::Bser);
        assert!(!request.server_encoding_explicit);
        assert_eq!(request.output_encoding, RequestOutputEncoding::BserV2);
        assert!(request.output_encoding_explicit);
        assert!(!request.pretty);
        assert!(!request.persistent);
        assert!(!request.no_spawn);
        assert!(!request.no_local);
    }

    #[test]
    fn compat_parser_accepts_upstream_bser_output_encoding_alias() {
        let Some(Ok(Invocation::Request(request))) =
            parse_compat_invocation(["watchman", "--output-encoding", "bser", "get-sockname"])
        else {
            panic!("expected request invocation");
        };

        assert_eq!(request.command, "get-sockname");
        assert_eq!(request.server_encoding, RequestServerEncoding::Bser);
        assert_eq!(request.output_encoding, RequestOutputEncoding::Bser);
        assert!(request.output_encoding_explicit);
    }

    #[test]
    fn compat_parser_accepts_server_encoding_flag() {
        let Some(Ok(Invocation::Request(request))) =
            parse_compat_invocation(["watchman", "--server-encoding", "json", "get-sockname"])
        else {
            panic!("expected request invocation");
        };

        assert_eq!(request.command, "get-sockname");
        assert_eq!(request.server_encoding, RequestServerEncoding::Json);
        assert!(request.server_encoding_explicit);
    }

    #[test]
    fn compat_parser_rejects_bser_v1_output_encoding() {
        let Some(Err(err)) =
            parse_compat_invocation(["watchman", "--output-encoding", "bser-v1", "get-sockname"])
        else {
            panic!("expected request parse error");
        };

        assert_eq!(
            err.to_string(),
            "Invalid encoding 'bser-v1', use one of json, bser or bser-v2"
        );
    }

    #[test]
    fn compat_parser_treats_no_spawn_as_request_flag() {
        let Some(Ok(Invocation::Request(request))) =
            parse_compat_invocation(["watchman", "--no-spawn", "get-sockname"])
        else {
            panic!("expected request invocation");
        };

        assert_eq!(request.command, "get-sockname");
        assert!(request.no_spawn);
        assert!(!request.no_local);
    }

    #[test]
    fn compat_parser_accepts_spawn_affecting_daemon_flags_for_requests() {
        let Some(Ok(Invocation::Request(request))) = parse_compat_invocation([
            "watchman",
            "-S",
            "-n",
            "--sockname",
            "/tmp/watchman.sock",
            "--named-pipe-path",
            "\\\\.\\pipe\\watchman",
            "--logfile",
            "/tmp/watchman.log",
            "--statefile",
            "/tmp/watchman.state",
            "--pidfile",
            "/tmp/watchman.pid",
            "get-sockname",
        ]) else {
            panic!("expected request invocation");
        };

        assert_eq!(request.command, "get-sockname");
        assert!(request.no_site_spawner);
        assert!(request.no_save_state);
        assert_eq!(request.sockname, Some(PathBuf::from("/tmp/watchman.sock")));
        assert_eq!(
            request.named_pipe_path,
            Some(PathBuf::from("\\\\.\\pipe\\watchman"))
        );
        assert_eq!(request.logfile, Some(PathBuf::from("/tmp/watchman.log")));
        assert_eq!(
            request.statefile,
            Some(PathBuf::from("/tmp/watchman.state"))
        );
        assert_eq!(request.pidfile, Some(PathBuf::from("/tmp/watchman.pid")));
    }

    #[test]
    fn compat_parser_accepts_startup_log_level_for_requests() {
        let Some(Ok(Invocation::Request(request))) =
            parse_compat_invocation(["watchman", "--log-level=2", "get-sockname"])
        else {
            panic!("expected request invocation");
        };

        assert_eq!(request.command, "get-sockname");
        assert_eq!(request.log_level, Some(crate::logging::LogLevel::Debug));
    }

    #[test]
    fn compat_parser_accepts_upstream_short_request_aliases() {
        let Some(Ok(Invocation::Request(request))) = parse_compat_invocation([
            "watchman",
            "-U",
            "/tmp/watchman.sock",
            "-o",
            "/tmp/watchman.log",
            "get-sockname",
        ]) else {
            panic!("expected request invocation");
        };

        assert_eq!(request.command, "get-sockname");
        assert_eq!(request.sockname, Some(PathBuf::from("/tmp/watchman.sock")));
        assert_eq!(request.logfile, Some(PathBuf::from("/tmp/watchman.log")));
    }

    #[test]
    fn compat_parser_accepts_no_pretty_flag() {
        let Some(Ok(Invocation::Request(request))) =
            parse_compat_invocation(["watchman", "--no-pretty", "get-sockname"])
        else {
            panic!("expected request invocation");
        };

        assert_eq!(request.command, "get-sockname");
        assert!(!request.pretty);
    }

    #[test]
    fn compat_parser_treats_no_local_as_request_flag() {
        let Some(Ok(Invocation::Request(request))) =
            parse_compat_invocation(["watchman", "--no-local", "get-sockname"])
        else {
            panic!("expected request invocation");
        };

        assert_eq!(request.command, "get-sockname");
        assert!(request.no_local);
    }

    #[test]
    fn compat_parser_treats_persistent_as_request_flag() {
        let Some(Ok(Invocation::Request(request))) =
            parse_compat_invocation(["watchman", "--persistent", "get-sockname"])
        else {
            panic!("expected request invocation");
        };

        assert_eq!(request.command, "get-sockname");
        assert!(request.persistent);
    }

    #[test]
    fn compat_parser_treats_short_persistent_as_request_flag() {
        let Some(Ok(Invocation::Request(request))) =
            parse_compat_invocation(["watchman", "-p", "get-sockname"])
        else {
            panic!("expected request invocation");
        };

        assert_eq!(request.command, "get-sockname");
        assert!(request.persistent);
    }

    #[test]
    fn compat_parser_recognizes_json_command_mode() {
        let Some(Ok(Invocation::Request(request))) =
            parse_compat_invocation(["watchman", "-j", "--sockname", "/tmp/watchman.sock"])
        else {
            panic!("expected request invocation");
        };

        assert!(request.json_stdin);
        assert!(request.command.is_empty());
        assert!(request.args.is_empty());
        assert_eq!(request.sockname, Some(PathBuf::from("/tmp/watchman.sock")));
    }

    #[test]
    fn compat_parser_routes_sockname_daemon_startup() {
        let Some(Ok(Invocation::Daemon(args))) =
            parse_compat_invocation(["watchman", "--foreground", "--sockname=/tmp/watchman.sock"])
        else {
            panic!("expected daemon invocation");
        };

        assert!(args.foreground);
        assert_eq!(args.unix_listener_path, PathBuf::from("/tmp/watchman.sock"));
    }

    #[test]
    fn compat_parser_routes_upstream_short_daemon_aliases() {
        let Some(Ok(Invocation::Daemon(args))) =
            parse_compat_invocation(["watchman", "-f", "-u", "/tmp/watchman.sock"])
        else {
            panic!("expected daemon invocation");
        };

        assert!(args.foreground);
        assert_eq!(args.unix_listener_path, PathBuf::from("/tmp/watchman.sock"));
    }

    #[test]
    fn compat_parser_routes_split_style_sockname_daemon_startup() {
        let Some(Ok(Invocation::Daemon(args))) = parse_compat_invocation([
            "watchman",
            "--foreground",
            "--sockname",
            "/tmp/watchman.sock",
            "--logfile",
            "/tmp/watchman.log",
        ]) else {
            panic!("expected daemon invocation");
        };

        assert!(args.foreground);
        assert_eq!(args.unix_listener_path, PathBuf::from("/tmp/watchman.sock"));
        assert_eq!(args.logfile, Some(PathBuf::from("/tmp/watchman.log")));
    }

    #[test]
    fn compat_parser_routes_bare_sockname_alias_to_null_request() {
        let Some(Ok(Invocation::Request(request))) =
            parse_compat_invocation(["watchman", "--sockname=/tmp/watchman.sock"])
        else {
            panic!("expected request invocation");
        };

        assert!(request.command.is_empty());
        assert_eq!(request.sockname, Some(PathBuf::from("/tmp/watchman.sock")));
    }

    struct EnvVarGuard {
        key: &'static str,
        old: Option<OsString>,
    }

    impl EnvVarGuard {
        fn set<K: AsRef<std::ffi::OsStr>>(key: &'static str, value: K) -> Self {
            let old = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, old }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            match self.old.as_ref() {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }

    fn env_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn parse_foreground_defaults_socket_path_when_omitted() {
        let _guard = env_test_lock();
        let runtime_dir = std::env::temp_dir().join("watchman-args-default-sock");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        {
            let _runtime_dir_guard = EnvVarGuard::set("XDG_RUNTIME_DIR", &runtime_dir);

            let args = Args::parse(["watchman", "--foreground"].into_iter().map(str::to_string))
                .expect("foreground startup should default the socket path");

            assert_eq!(args.unix_listener_path, super::default_socket_path());
        }

        let _ = std::fs::remove_dir_all(&runtime_dir);
    }

    #[test]
    fn cli_foreground_without_socket_becomes_daemon_with_default_socket() {
        let _guard = env_test_lock();
        let runtime_dir = std::env::temp_dir().join("watchman-cli-default-sock");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        {
            let _runtime_dir_guard = EnvVarGuard::set("XDG_RUNTIME_DIR", &runtime_dir);

            let cli = Cli::from_iter_safe(["watchman", "--foreground"]).unwrap();
            let Invocation::Daemon(args) = cli.into_invocation().unwrap() else {
                panic!("expected daemon invocation");
            };

            assert_eq!(args.unix_listener_path, super::default_socket_path());
        }

        let _ = std::fs::remove_dir_all(&runtime_dir);
    }

    #[cfg(windows)]
    #[test]
    fn parse_selects_upstream_default_named_pipe_path_on_windows() {
        let args = Args::parse(["watchman", "--foreground"].into_iter().map(str::to_string))
            .expect("foreground startup should default the named pipe path");

        assert_eq!(
            args.named_pipe_path,
            Some(super::default_named_pipe_path().expect("Windows user name should be available"))
        );
    }
}
</file>

<file path="crates/watchman/src/main.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use anyhow::Context;
use watchman::args::Args;
use watchman::args::Cli;
use watchman::args::Command;
use watchman::args::Invocation;
use watchman::args::RequestCommand;
use watchman::args::RequestOutputEncoding;
use watchman::args::RequestServerEncoding;
use watchman::args::parse_compat_invocation;
use watchman::daemon::{run_foreground, spawn_background};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    run_main().await
}

async fn run_main() -> anyhow::Result<()> {
    let argv = std::env::args_os().collect::<Vec<_>>();
    if should_print_version(&argv) {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let cli = match Cli::from_iter_safe(argv.clone()) {
        Ok(cli) => cli,
        Err(err) => match parse_compat_invocation(argv) {
            Some(Ok(invocation)) => return dispatch(invocation).await,
            Some(Err(parse_err)) => {
                eprintln!("{parse_err}");
                std::process::exit(64);
            }
            None => err.exit(),
        },
    };

    dispatch(cli.into_invocation()?).await
}

fn should_print_version(argv: &[std::ffi::OsString]) -> bool {
    argv.iter()
        .skip(1)
        .any(|arg| matches!(arg.to_str(), Some("--version" | "-v")))
}

async fn dispatch(invocation: Invocation) -> anyhow::Result<()> {
    match invocation {
        Invocation::Command(Command::Audit(cmd)) => cmd.run().await,
        Invocation::Command(Command::Diag(cmd)) => cmd.run().await,
        Invocation::Command(Command::Rage(cmd)) => cmd.run().await,
        Invocation::Request(request) => {
            #[cfg(unix)]
            {
                run_request(request)
            }
            #[cfg(windows)]
            {
                run_request(request).await
            }
            #[cfg(not(any(unix, windows)))]
            {
                run_request(request)
            }
        }
        Invocation::Daemon(args) => {
            if args.foreground || args.inetd {
                run_foreground(args)
            } else {
                spawn_background(args)
            }
        }
    }
}

#[cfg(unix)]
fn run_request(mut request: RequestCommand) -> anyhow::Result<()> {
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::time::Duration;

    let mut request_value = build_request(&mut request)?;
    if let Err(response) = validate_cli_request(&mut request_value) {
        write_cli_responses(&request, vec![response])?;
        std::process::exit(1);
    }
    let is_null_request = request_value.is_empty();
    let explicit_socket = request
        .sockname
        .clone()
        .or_else(|| std::env::var_os("WATCHMAN_SOCK").map(PathBuf::from));
    let allow_spawn = !request.no_spawn;

    let (_socket, mut stream) = match explicit_socket {
        Some(socket) => {
            let stream = match UnixStream::connect(&socket) {
                Ok(stream) => stream,
                Err(err) if allow_spawn && error_kind_allows_spawn(&err) => {
                    spawn_requested_daemon(&request)?;
                    if is_null_request {
                        return Ok(());
                    }
                    UnixStream::connect(&socket).map_err(|connect_err| {
                        anyhow::Error::new(connect_err).context(format!(
                            "spawned a background daemon for explicit socket {}, but could not connect",
                            socket.display()
                        ))
                    })?
                }
                Err(_err)
                    if request.no_spawn
                        && !request.no_local
                        && command_supports_client_mode(&request_value) =>
                {
                    return write_local_client_mode_response(&request, &request_value, &socket);
                }
                Err(err) => return Err(err.into()),
            };
            (socket, stream)
        }
        None => match connect_existing_request_socket() {
            Ok(result) => result,
            Err(err) if allow_spawn => {
                spawn_requested_daemon(&request)?;
                if is_null_request {
                    return Ok(());
                }
                connect_existing_request_socket().map_err(|connect_err| {
                    connect_err.context(format!(
                        "spawned a background daemon after connect/discovery failed ({err}), but could not reach the published socket"
                    ))
                })?
            }
            Err(err)
                if request.no_spawn
                    && !request.no_local
                    && command_supports_client_mode(&request_value)
                    && error_allows_client_mode(&err) =>
            {
                let socket_path = request_socket_path(&request);
                return write_local_client_mode_response(&request, &request_value, &socket_path);
            }
            Err(err) => return Err(err),
        },
    };
    watchman::daemon::set_unix_stream_read_timeout(
        &stream,
        if request.persistent {
            None
        } else {
            Some(Duration::from_secs(2))
        },
    )?;

    if is_null_request {
        return Ok(());
    }

    let payload = match request.server_encoding {
        RequestServerEncoding::Json => {
            let mut payload = serde_json::to_vec(&request_value)?;
            payload.push(b'\n');
            payload
        }
        RequestServerEncoding::Bser => serde_bser::serialize_v1(Vec::new(), &request_value)?,
        RequestServerEncoding::BserV2 => serde_bser::ser::serialize(Vec::new(), &request_value)?,
    };
    stream.write_all(&payload)?;
    let (responses, closed) = match request.server_encoding {
        RequestServerEncoding::Json => read_json_responses(&mut stream)?,
        RequestServerEncoding::Bser | RequestServerEncoding::BserV2 => {
            read_bser_responses(&mut stream)?
        }
    };
    write_cli_responses(&request, responses)?;
    if request.persistent && closed {
        anyhow::bail!("watchman persistent session ended after server closed the socket");
    }

    Ok(())
}

#[cfg(unix)]
fn connect_existing_request_socket()
-> anyhow::Result<(std::path::PathBuf, std::os::unix::net::UnixStream)> {
    use std::os::unix::net::UnixStream;

    let discovery_result = watchman::daemon::read_discovery_socket_path();
    let default_socket = watchman::daemon::default_socket_path();
    let mut candidates = Vec::new();

    if let Ok(socket) = discovery_result.as_ref() {
        candidates.push(socket.clone());
    }
    if !candidates
        .iter()
        .any(|candidate| candidate == &default_socket)
        && default_socket.exists()
    {
        candidates.push(default_socket);
    }

    let mut last_error = None;
    for socket in candidates {
        match UnixStream::connect(&socket) {
            Ok(stream) => return Ok((socket, stream)),
            Err(err) => last_error = Some((socket, err)),
        }
    }

    if let Some((socket, err)) = last_error {
        return Err(err).with_context(|| {
            format!(
                "failed to connect to watchman socket at {}",
                socket.display()
            )
        });
    }

    match discovery_result {
        Ok(socket) => anyhow::bail!(
            "failed to connect to watchman socket at {}",
            socket.display()
        ),
        Err(err) => Err(err),
    }
}

#[cfg(unix)]
fn spawn_requested_daemon(request: &RequestCommand) -> anyhow::Result<()> {
    spawn_background(Args {
        foreground: false,
        inetd: false,
        no_site_spawner: request.no_site_spawner,
        unix_listener_path: request_socket_path(request),
        named_pipe_path: request.named_pipe_path.clone(),
        logfile: request.logfile.clone(),
        log_level: request.log_level,
        verbose: request.verbose,
        statefile: request.statefile.clone(),
        no_save_state: request.no_save_state,
        pidfile: request.pidfile.clone(),
    })
}

#[cfg(windows)]
async fn run_request(mut request: RequestCommand) -> anyhow::Result<()> {
    use tokio::io::AsyncWriteExt;

    let mut request_value = build_request(&mut request)?;
    if let Err(response) = validate_cli_request(&mut request_value) {
        write_cli_responses(&request, vec![response])?;
        std::process::exit(1);
    }
    let is_null_request = request_value.is_empty();
    let pipe = request
        .named_pipe_path
        .clone()
        .map(Ok)
        .unwrap_or_else(watchman::args::default_named_pipe_path)?;
    // Pass the resolved default to the spawned daemon too, so it binds the
    // same pipe that this request will retry.
    request.named_pipe_path = Some(pipe.clone());
    let allow_spawn = !request.no_spawn;

    let mut stream = match watchman::named_pipe::NamedPipe::connect(pipe.clone()).await {
        Ok(stream) => stream,
        Err(err) if allow_spawn && error_allows_spawn(&err) => {
            spawn_requested_daemon(&request)?;
            if is_null_request {
                return Ok(());
            }
            connect_spawned_named_pipe(pipe.clone())
                .await
                .context(format!(
                    "spawned a background daemon for named pipe {}, but could not connect",
                    pipe.display()
                ))?
        }
        Err(err) => return Err(err.into()),
    };

    if is_null_request {
        return Ok(());
    }

    let payload = match request.server_encoding {
        RequestServerEncoding::Json => {
            let mut payload = serde_json::to_vec(&request_value)?;
            payload.push(b'\n');
            payload
        }
        RequestServerEncoding::Bser => serde_bser::serialize_v1(Vec::new(), &request_value)?,
        RequestServerEncoding::BserV2 => serde_bser::ser::serialize(Vec::new(), &request_value)?,
    };
    stream.write_all(&payload).await?;
    let (responses, closed) = match request.server_encoding {
        RequestServerEncoding::Json => read_json_responses(&mut stream, request.persistent).await?,
        RequestServerEncoding::Bser | RequestServerEncoding::BserV2 => {
            read_bser_responses(&mut stream, request.persistent).await?
        }
    };
    write_cli_responses(&request, responses)?;
    if request.persistent && closed {
        anyhow::bail!("watchman persistent session ended after server closed the named pipe");
    }

    Ok(())
}

#[cfg(windows)]
async fn connect_spawned_named_pipe(
    pipe: std::path::PathBuf,
) -> anyhow::Result<watchman::named_pipe::NamedPipe> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match watchman::named_pipe::NamedPipe::connect(pipe.clone()).await {
            Ok(stream) => return Ok(stream),
            Err(err) if error_allows_spawn(&err) && tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            Err(err) => return Err(err.into()),
        }
    }
}

#[cfg(windows)]
fn error_allows_spawn(err: &watchman::Error) -> bool {
    matches!(err, watchman::Error::Connect { source, .. } if error_kind_allows_spawn(source))
}

#[cfg(windows)]
fn error_kind_allows_spawn(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
    )
}

#[cfg(windows)]
fn spawn_requested_daemon(request: &RequestCommand) -> anyhow::Result<()> {
    spawn_background(Args {
        foreground: false,
        inetd: false,
        no_site_spawner: request.no_site_spawner,
        unix_listener_path: request.sockname.clone().unwrap_or_default(),
        named_pipe_path: request.named_pipe_path.clone(),
        logfile: request.logfile.clone(),
        log_level: request.log_level,
        verbose: request.verbose,
        statefile: request.statefile.clone(),
        no_save_state: request.no_save_state,
        pidfile: request.pidfile.clone(),
    })
}

#[cfg(unix)]
fn request_socket_path(request: &RequestCommand) -> std::path::PathBuf {
    request
        .sockname
        .clone()
        .unwrap_or_else(watchman::daemon::default_socket_path)
}

#[cfg(not(any(unix, windows)))]
fn run_request(_request: RequestCommand) -> anyhow::Result<()> {
    anyhow::bail!("watchman CLI request mode currently supports Unix domain sockets only")
}

fn build_request(request: &mut RequestCommand) -> anyhow::Result<Vec<serde_json::Value>> {
    if request.json_stdin {
        let mut stdin = std::io::stdin().lock();
        let mut payload = Vec::new();
        std::io::Read::read_to_end(&mut stdin, &mut payload)?;
        if payload.iter().all(|byte| byte.is_ascii_whitespace()) {
            anyhow::bail!("--json-command expected a JSON array request on stdin");
        }
        let (request_value, input_encoding) = decode_stdin_request(&payload)?;
        if !request.server_encoding_explicit {
            request.server_encoding = match input_encoding {
                StdinRequestEncoding::Json => request.server_encoding,
                StdinRequestEncoding::BserV1 => RequestServerEncoding::Bser,
                StdinRequestEncoding::BserV2 => RequestServerEncoding::BserV2,
            };
        }
        if !request.output_encoding_explicit && !request.pretty {
            request.output_encoding = match input_encoding {
                StdinRequestEncoding::Json => request.output_encoding,
                StdinRequestEncoding::BserV1 => RequestOutputEncoding::Bser,
                StdinRequestEncoding::BserV2 => RequestOutputEncoding::BserV2,
            };
        }
        return Ok(request_value);
    }

    if request.command.is_empty() && request.args.is_empty() {
        return Ok(Vec::new());
    }

    let mut values = Vec::with_capacity(request.args.len() + 1);
    values.push(serde_json::Value::String(request.command.clone()));
    values.extend(
        request
            .args
            .iter()
            .map(|arg| serde_json::Value::String(arg.clone())),
    );
    Ok(values)
}

#[cfg(any(unix, windows))]
fn validate_cli_request(request: &mut [serde_json::Value]) -> Result<(), serde_json::Value> {
    let Some(command) = request.first().and_then(|value| value.as_str()) else {
        return Ok(());
    };
    if !uses_cli_root_validator(command) {
        return Ok(());
    }
    if request.len() < 2 {
        return Err(cli_validation_error("wrong number of arguments"));
    }

    let Some(path) = request.get(1).and_then(|value| value.as_str()) else {
        return Err(cli_validation_error(
            "second argument must be a string expressing the path to the watch",
        ));
    };

    let resolved = std::fs::canonicalize(path).map_err(|err| {
        cli_validation_error(&format!(
            "Could not resolve {path} to the canonical watch path: {err}"
        ))
    })?;
    request[1] = serde_json::Value::String(resolved.display().to_string());
    Ok(())
}

#[cfg(any(unix, windows))]
fn uses_cli_root_validator(command: &str) -> bool {
    matches!(
        command,
        "clock"
            | "debug-ageout"
            | "debug-get-subscriptions"
            | "debug-recrawl"
            | "debug-root-status"
            | "debug-set-parallel-crawl"
            | "debug-show-cursors"
            | "debug-status"
            | "debug-symlink-target-cache"
            | "debug-watcher-info"
            | "debug-watcher-info-clear"
            | "find"
            | "flush-subscriptions"
            | "get-config"
            | "query"
            | "since"
            | "state-enter"
            | "state-leave"
            | "subscribe"
            | "trigger"
            | "trigger-del"
            | "trigger-list"
            | "unsubscribe"
            | "watch"
            | "watch-del"
            | "watch-project"
    )
}

#[cfg(any(unix, windows))]
fn cli_validation_error(message: &str) -> serde_json::Value {
    serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "error": format!("failed to validate command: {message}"),
        "cli_validated": true,
    })
}

enum StdinRequestEncoding {
    Json,
    BserV1,
    BserV2,
}

fn decode_stdin_request(
    payload: &[u8],
) -> anyhow::Result<(Vec<serde_json::Value>, StdinRequestEncoding)> {
    if let Ok(value) = serde_json::from_slice::<serde_json::Value>(payload) {
        let serde_json::Value::Array(request) = value else {
            anyhow::bail!("--json-command expected a JSON array request on stdin");
        };
        return Ok((request, StdinRequestEncoding::Json));
    }

    let (request, input_encoding) = decode_bser_request(payload).context(
        "failed to parse stdin JSON or BSER request; --json-command expected a JSON array or BSER request on stdin",
    )?;
    Ok((request, input_encoding))
}

fn decode_bser_request(
    data: &[u8],
) -> anyhow::Result<(Vec<serde_json::Value>, StdinRequestEncoding)> {
    let (data, encoding) = normalize_bser_request(data)?;
    let request: Vec<serde_bser::value::Value> = serde_bser::from_slice(&data)?;
    Ok((
        request
            .into_iter()
            .map(bser_value_to_json)
            .collect::<anyhow::Result<Vec<_>>>()?,
        encoding,
    ))
}

fn bser_value_to_json(value: serde_bser::value::Value) -> anyhow::Result<serde_json::Value> {
    Ok(match value {
        serde_bser::value::Value::Array(values) => serde_json::Value::Array(
            values
                .into_iter()
                .map(bser_value_to_json)
                .collect::<anyhow::Result<Vec<_>>>()?,
        ),
        serde_bser::value::Value::Object(entries) => serde_json::Value::Object(
            entries
                .into_iter()
                .map(|(key, value)| Ok((key, bser_value_to_json(value)?)))
                .collect::<anyhow::Result<serde_json::Map<String, serde_json::Value>>>()?,
        ),
        serde_bser::value::Value::ByteString(bytes) => serde_json::Value::String(bytes.try_into()?),
        serde_bser::value::Value::Integer(number) => serde_json::Value::Number(number.into()),
        serde_bser::value::Value::Real(number) => serde_json::Number::from_f64(number)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        serde_bser::value::Value::Bool(value) => serde_json::Value::Bool(value),
        serde_bser::value::Value::Null => serde_json::Value::Null,
        serde_bser::value::Value::Utf8String(text) => serde_json::Value::String(text),
    })
}

fn normalize_bser_request(data: &[u8]) -> anyhow::Result<(Vec<u8>, StdinRequestEncoding)> {
    match data.get(..2) {
        Some([0, 1]) => {
            let mut normalized = Vec::with_capacity(data.len() + 4);
            normalized.extend_from_slice(&[0, 2, 0, 0, 0, 0]);
            normalized.extend_from_slice(&data[2..]);
            Ok((normalized, StdinRequestEncoding::BserV1))
        }
        Some([0, 2]) => Ok((data.to_vec(), StdinRequestEncoding::BserV2)),
        Some(magic) => anyhow::bail!("invalid BSER header: {magic:?}"),
        None => anyhow::bail!("empty BSER request"),
    }
}

#[cfg(unix)]
fn command_supports_client_mode(request: &[serde_json::Value]) -> bool {
    match request.first().and_then(|value| value.as_str()) {
        Some("version" | "list-capabilities" | "get-sockname" | "find") => true,
        Some("query") => request
            .get(2)
            .and_then(|value| value.get("since"))
            .and_then(|since| since.as_object())
            .and_then(|since| since.get("scm"))
            .is_none(),
        _ => false,
    }
}

#[cfg(unix)]
fn error_allows_client_mode(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(error_kind_allows_spawn)
    })
}

#[cfg(unix)]
fn error_kind_allows_spawn(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
    )
}

#[cfg(unix)]
fn write_local_client_mode_response(
    request: &RequestCommand,
    request_value: &[serde_json::Value],
    sockname: &std::path::Path,
) -> anyhow::Result<()> {
    let responses = watchman::protocol::handle_client_mode_request(
        request_value,
        &sockname.display().to_string(),
    )
    .ok_or_else(|| anyhow::anyhow!("client mode not available for this command"))?;

    write_cli_responses(request, responses)
}

#[cfg(any(unix, windows))]
fn write_cli_responses(
    request: &RequestCommand,
    responses: Vec<serde_json::Value>,
) -> anyhow::Result<()> {
    use std::io::Write;

    match request.output_encoding {
        RequestOutputEncoding::Json => {
            for response in responses {
                let text = if request.pretty {
                    serde_json::to_string_pretty(&response)?
                } else {
                    serde_json::to_string(&response)?
                };
                println!("{text}");
            }
        }
        RequestOutputEncoding::Bser | RequestOutputEncoding::BserV2 => {
            let mut stdout = std::io::stdout();
            for response in responses {
                let payload = match request.output_encoding {
                    RequestOutputEncoding::Bser => serde_bser::serialize_v1(Vec::new(), &response)?,
                    RequestOutputEncoding::BserV2 => {
                        serde_bser::ser::serialize(Vec::new(), &response)?
                    }
                    RequestOutputEncoding::Json => unreachable!("JSON handled above"),
                };
                stdout.write_all(&payload)?;
            }
        }
    }

    Ok(())
}

#[cfg(windows)]
async fn read_json_responses(
    stream: &mut watchman::named_pipe::NamedPipe,
    persistent: bool,
) -> anyhow::Result<(Vec<serde_json::Value>, bool)> {
    use tokio::io::AsyncReadExt;

    let mut buffer = Vec::new();
    let mut responses = Vec::new();
    let mut chunk = [0; 4096];
    let mut closed = false;
    loop {
        let timeout = if persistent {
            None
        } else if responses.is_empty() {
            Some(std::time::Duration::from_secs(30))
        } else {
            Some(std::time::Duration::from_secs(2))
        };
        let read = match timeout {
            Some(timeout) => match tokio::time::timeout(timeout, stream.read(&mut chunk)).await {
                Ok(result) => result?,
                Err(_) if responses.is_empty() => {
                    anyhow::bail!("timed out waiting for a response from the watchman server")
                }
                Err(_) => break,
            },
            None => stream.read(&mut chunk).await?,
        };
        if read == 0 {
            closed = true;
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        while let Some(newline) = buffer.iter().position(|byte| *byte == b'\n') {
            let line = buffer.drain(..=newline).collect::<Vec<_>>();
            let line = &line[..line.len() - 1];
            if !line.is_empty() {
                responses.push(serde_json::from_slice(line)?);
            }
        }
    }

    if !buffer.is_empty() {
        responses.push(serde_json::from_slice(&buffer)?);
    }
    if responses.is_empty() {
        anyhow::bail!("watchman server closed the named pipe without replying");
    }
    Ok((responses, closed))
}

#[cfg(unix)]
fn read_json_responses(
    stream: &mut std::os::unix::net::UnixStream,
) -> anyhow::Result<(Vec<serde_json::Value>, bool)> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut buffer = Vec::new();
    let mut responses = Vec::new();
    let mut chunk = [0; 4096];
    let mut closed = false;
    loop {
        match std::io::Read::read(stream, &mut chunk) {
            Ok(0) => {
                closed = true;
                break;
            }
            Ok(read) => {
                buffer.extend_from_slice(&chunk[..read]);
                while let Some(newline) = buffer.iter().position(|byte| *byte == b'\n') {
                    let line = buffer.drain(..=newline).collect::<Vec<_>>();
                    let line = &line[..line.len() - 1];
                    if line.is_empty() {
                        continue;
                    }
                    responses.push(serde_json::from_slice(line)?);
                }
            }
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::TimedOut =>
            {
                if responses.is_empty() && std::time::Instant::now() < deadline {
                    continue;
                }
                if responses.is_empty() {
                    return Err(err.into());
                }
                break;
            }
            Err(err) => return Err(err.into()),
        }
    }

    if !buffer.is_empty() {
        responses.push(serde_json::from_slice(&buffer)?);
    }
    if responses.is_empty() {
        anyhow::bail!("watchman server closed the socket without replying");
    }
    Ok((responses, closed))
}

#[cfg(windows)]
async fn read_bser_responses(
    stream: &mut watchman::named_pipe::NamedPipe,
    persistent: bool,
) -> anyhow::Result<(Vec<serde_json::Value>, bool)> {
    use tokio::io::AsyncReadExt;

    let mut buffer = Vec::new();
    let mut responses = Vec::new();
    let mut chunk = [0; 4096];
    let mut closed = false;
    loop {
        let timeout = if persistent {
            None
        } else if responses.is_empty() {
            Some(std::time::Duration::from_secs(30))
        } else {
            Some(std::time::Duration::from_secs(2))
        };
        let read = match timeout {
            Some(timeout) => match tokio::time::timeout(timeout, stream.read(&mut chunk)).await {
                Ok(result) => result?,
                Err(_) if responses.is_empty() => {
                    anyhow::bail!("timed out waiting for a response from the watchman server")
                }
                Err(_) => break,
            },
            None => stream.read(&mut chunk).await?,
        };
        if read == 0 {
            closed = true;
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        while let Some(frame_len) = bser_frame_len(&buffer) {
            if buffer.len() < frame_len {
                break;
            }
            let frame = buffer.drain(..frame_len).collect::<Vec<_>>();
            responses.push(decode_bser_response(&frame)?);
        }
    }

    if !buffer.is_empty() {
        anyhow::bail!("watchman server returned an incomplete BSER response frame");
    }
    if responses.is_empty() {
        anyhow::bail!("watchman server closed the named pipe without replying");
    }
    Ok((responses, closed))
}

#[cfg(unix)]
fn read_bser_responses(
    stream: &mut std::os::unix::net::UnixStream,
) -> anyhow::Result<(Vec<serde_json::Value>, bool)> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut buffer = Vec::new();
    let mut responses = Vec::new();
    let mut chunk = [0; 4096];
    let mut closed = false;
    loop {
        match std::io::Read::read(stream, &mut chunk) {
            Ok(0) => {
                closed = true;
                break;
            }
            Ok(read) => {
                buffer.extend_from_slice(&chunk[..read]);
                while let Some(frame_len) = bser_frame_len(&buffer) {
                    if buffer.len() < frame_len {
                        break;
                    }
                    let frame = buffer.drain(..frame_len).collect::<Vec<_>>();
                    responses.push(decode_bser_response(&frame)?);
                }
            }
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::TimedOut =>
            {
                if responses.is_empty() && std::time::Instant::now() < deadline {
                    continue;
                }
                if responses.is_empty() {
                    return Err(err.into());
                }
                break;
            }
            Err(err) => return Err(err.into()),
        }
    }

    if !buffer.is_empty() {
        anyhow::bail!("watchman server returned an incomplete BSER response frame");
    }
    if responses.is_empty() {
        anyhow::bail!("watchman server closed the socket without replying");
    }
    Ok((responses, closed))
}

#[cfg(any(unix, windows))]
fn decode_bser_response(frame: &[u8]) -> anyhow::Result<serde_json::Value> {
    let normalized = match frame.get(..2) {
        Some([0, 1]) => {
            let mut normalized = Vec::with_capacity(frame.len() + 4);
            normalized.extend_from_slice(&[0, 2, 0, 0, 0, 0]);
            normalized.extend_from_slice(&frame[2..]);
            normalized
        }
        Some([0, 2]) => frame.to_vec(),
        Some(magic) => anyhow::bail!("invalid BSER header: {magic:?}"),
        None => anyhow::bail!("empty BSER response"),
    };
    let value: serde_bser::value::Value = serde_bser::from_slice(&normalized)?;
    bser_value_to_json(value)
}

#[cfg(any(unix, windows))]
fn bser_frame_len(buffer: &[u8]) -> Option<usize> {
    if buffer.len() < 2 {
        return None;
    }
    let len_offset = match &buffer[..2] {
        [0, 1] => 2,
        [0, 2] => 6,
        _ => return None,
    };
    let (payload_len, payload_offset) = parse_bser_int(buffer, len_offset)?;
    if payload_len < 0 {
        return None;
    }
    payload_offset.checked_add(payload_len as usize)
}

#[cfg(any(unix, windows))]
fn parse_bser_int(buffer: &[u8], offset: usize) -> Option<(i64, usize)> {
    let opcode = *buffer.get(offset)?;
    match opcode {
        0x03 => Some((
            i8::from_le_bytes([*buffer.get(offset + 1)?]) as i64,
            offset + 2,
        )),
        0x04 => {
            let end = offset + 3;
            let bytes: [u8; 2] = buffer.get(offset + 1..end)?.try_into().ok()?;
            Some((i16::from_le_bytes(bytes) as i64, end))
        }
        0x05 => {
            let end = offset + 5;
            let bytes: [u8; 4] = buffer.get(offset + 1..end)?.try_into().ok()?;
            Some((i32::from_le_bytes(bytes) as i64, end))
        }
        0x06 => {
            let end = offset + 9;
            let bytes: [u8; 8] = buffer.get(offset + 1..end)?.try_into().ok()?;
            Some((i64::from_le_bytes(bytes), end))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[cfg(any(unix, windows))]
    use super::{cli_validation_error, validate_cli_request};

    #[cfg(any(unix, windows))]
    #[test]
    fn cli_validation_errors_include_cli_validated_marker() {
        let error = cli_validation_error("wrong number of arguments");
        assert_eq!(error["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(
            error["error"],
            "failed to validate command: wrong number of arguments"
        );
        assert_eq!(error["cli_validated"], true);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn cli_root_validator_rejects_missing_root_argument() {
        let mut request = vec![json!("get-config")];
        let error = validate_cli_request(&mut request).unwrap_err();
        assert_eq!(
            error["error"],
            "failed to validate command: wrong number of arguments"
        );
        assert_eq!(error["cli_validated"], true);
    }

    #[cfg(windows)]
    #[test]
    fn missing_named_pipe_allows_daemon_spawn() {
        let error = watchman::Error::Connect {
            endpoint: std::path::PathBuf::from(r"\\.\pipe\missing-watchman-test"),
            source: Box::new(std::io::Error::from(std::io::ErrorKind::NotFound)),
        };

        assert!(super::error_allows_spawn(&error));
    }
}
</file>

<file path="crates/watchman-client/src/client.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! This module provides a client to the watchman file watching service.
//!
//! Start with the [Connector](struct.Connector.html) struct and use
//! it to connect and return a [Client](struct.Client.html) struct,
//! [Client::resolve_root](struct.Client.html#method.resolve_root) to
//! resolve a path and initiate a watch, and then
//! [Client::query](struct.Client.html#method.query) to perform
//! a query, or [Client::subscribe](struct.Client.html#method.subscribe)
//! to subscribe to file changes in real time.
//!
//! This example shows how to connect and expand a glob from the
//! current working directory:
//!
//! ```no_run
//! use watchman_client::prelude::*;
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let mut client = Connector::new().connect().await?;
//!     let resolved = client
//!         .resolve_root(CanonicalPath::canonicalize(".")?)
//!         .await?;
//!
//!     let files = client.glob(&resolved, &["**/*.rs"]).await?;
//!     println!("files: {:#?}", files);
//!     Ok(())
//! }
//! ```
#![cfg_attr(fbcode_build, deny(warnings))]

use std::collections::HashMap;
use std::collections::VecDeque;
use std::marker::PhantomData;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use bytes::Bytes;
use bytes::BytesMut;
use futures::future::FutureExt;
use futures::stream::StreamExt;
use serde_bser::de::Bunser;
use serde_bser::de::SliceRead;
pub use serde_bser::value::Value;
use thiserror::Error;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio::sync::mpsc::Receiver;
use tokio::sync::mpsc::Sender;
use tokio::sync::mpsc::error::TrySendError;
use tokio_util::codec::Decoder;
use tokio_util::codec::FramedRead;

use crate::COMMAND_SHUTDOWN_SERVER;
use crate::fields::NameOnly;
use crate::fields::QueryFieldList;
use crate::pdu::*;
use crate::transport;
use crate::transport::ReadWriteStream;

static SUB_ID: AtomicUsize = AtomicUsize::new(1);
const MAX_PENDING_SUBSCRIPTION_DATA: usize = 256;
const SUBSCRIPTION_CHANNEL_CAPACITY: usize = MAX_PENDING_SUBSCRIPTION_DATA + 1;

#[derive(Error)]
pub enum ConnectionLost {
    #[error("Client task exited")]
    ClientTaskExited,

    #[error("Client task failed")]
    Error(String),
}

impl std::fmt::Debug for ConnectionLost {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ClientTaskExited => formatter.write_str("ClientTaskExited"),
            Self::Error(_) => formatter.write_str("ClientTaskFailed"),
        }
    }
}

#[derive(Error)]
pub enum Error {
    #[error("Unsupported platform: {0}")]
    UnsupportedPlatform(&'static str),

    #[error("Failed to connect to Watchman")]
    ConnectionError(tokio::io::Error),

    #[error("Lost connection to watchman")]
    ConnectionLost(#[from] ConnectionLost),

    #[error("Watchman connection discovery failed")]
    ConnectionDiscovery {
        /// The executable used for discovery. This remains available to callers
        /// for targeted diagnostics, but is intentionally not rendered by this
        /// error's `Display` or `Debug` implementations.
        watchman_path: PathBuf,
        /// A stable, payload-free summary of the failure.
        reason: String,
        /// The command's exit status, when the command was successfully
        /// started. A spawn failure has no exit status.
        status: Option<ExitStatus>,
        /// The command's stderr, retained for callers that need diagnostics.
        /// It is intentionally not rendered by this error's `Display` or
        /// `Debug` implementations.
        stderr: String,
    },
    #[error("The Watchman server reported an error")]
    WatchmanServerError { message: String, command: String },
    #[error("The Watchman server reported an error")]
    WatchmanResponseError { message: String },
    #[error("The Watchman server did not return `{fieldname}`")]
    MissingField {
        fieldname: &'static str,
        command: String,
        response: String,
    },

    #[error("Failed to deserialize a Watchman response")]
    Deserialize {
        data: Vec<u8>,
        #[source]
        source: anyhow::Error,
    },

    #[error("Seriaization error")]
    Serialize {
        #[source]
        source: anyhow::Error,
    },

    #[error("Failed to connect to Watchman")]
    Connect {
        endpoint: PathBuf,
        #[source]
        source: Box<std::io::Error>,
    },
}

impl std::fmt::Debug for Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Errors often hold protocol bytes, server messages, or a path copied
        // from the environment. Keep those values available as typed fields,
        // but do not leak them through routine diagnostics.
        match self {
            Self::UnsupportedPlatform(platform) => formatter
                .debug_tuple("UnsupportedPlatform")
                .field(platform)
                .finish(),
            Self::ConnectionError(error) => formatter
                .debug_struct("ConnectionError")
                .field("kind", &error.kind())
                .finish(),
            Self::ConnectionLost(error) => formatter
                .debug_tuple("ConnectionLost")
                .field(error)
                .finish(),
            Self::ConnectionDiscovery { status, .. } => formatter
                .debug_struct("ConnectionDiscovery")
                .field("status", status)
                .finish(),
            Self::WatchmanServerError { .. } => formatter.write_str("WatchmanServerError"),
            Self::WatchmanResponseError { .. } => formatter.write_str("WatchmanResponseError"),
            Self::MissingField { .. } => formatter.write_str("MissingField"),
            Self::Deserialize { .. } => formatter.write_str("Deserialize"),
            Self::Serialize { .. } => formatter.write_str("Serialize"),
            Self::Connect { .. } => formatter.write_str("Connect"),
        }
    }
}

/// A platform-native Watchman connection endpoint.
///
/// Watchman uses Unix domain sockets on Unix platforms and named pipes on
/// Windows.  This type lets callers choose an endpoint without making the
/// connection and discovery APIs platform-specific.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Endpoint {
    /// A Unix domain socket path.
    #[cfg(unix)]
    UnixSocket(PathBuf),

    /// A Windows named-pipe path.
    #[cfg(windows)]
    NamedPipe(PathBuf),
}

#[derive(Error)]
pub(crate) enum TaskError {
    #[error("I/O error while communicating with Watchman")]
    Io(#[from] std::io::Error),

    #[error("Task is shutting down")]
    Shutdown,

    #[error("EOF on Watchman socket")]
    Eof,

    #[error("Failed to deserialize a Watchman response")]
    Deserialize {
        #[source]
        source: anyhow::Error,
        data: Vec<u8>,
    },

    #[error("Watchman response frame exceeds the maximum size")]
    FrameTooLarge,
}

impl std::fmt::Debug for TaskError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => formatter
                .debug_struct("Io")
                .field("kind", &error.kind())
                .finish(),
            Self::Shutdown => formatter.write_str("Shutdown"),
            Self::Eof => formatter.write_str("Eof"),
            Self::Deserialize { .. } => formatter.write_str("Deserialize"),
            Self::FrameTooLarge => formatter.write_str("FrameTooLarge"),
        }
    }
}

#[derive(Clone, Default)]
pub struct Connector {
    watchman_cli_path: Option<PathBuf>,
    endpoint: Option<Endpoint>,
    watchman_sock: Option<Endpoint>,
}

impl Connector {
    pub fn new() -> Self {
        Self {
            // Keep this eager read for compatibility with the existing
            // builder: the environment at construction time is the one a
            // Connector observes.  It remains distinct from an explicitly
            // configured endpoint so a later builder call can override it.
            watchman_sock: std::env::var_os("WATCHMAN_SOCK").map(endpoint_from_path),
            ..Self::default()
        }
    }

    pub fn watchman_cli_path<P: AsRef<Path>>(mut self, path: P) -> Self {
        self.watchman_cli_path = Some(path.as_ref().to_path_buf());
        self
    }

    /// Use this endpoint instead of environment or command-line discovery.
    pub fn endpoint(mut self, endpoint: Endpoint) -> Self {
        self.endpoint = Some(endpoint);
        self
    }

    /// Use a Unix domain socket instead of environment or command-line
    /// discovery.
    #[cfg(unix)]
    pub fn unix_domain_socket<P: AsRef<Path>>(self, path: P) -> Self {
        self.endpoint(Endpoint::UnixSocket(path.as_ref().to_path_buf()))
    }

    /// Use a Windows named pipe instead of environment or command-line
    /// discovery.
    #[cfg(windows)]
    pub fn named_pipe_path<P: AsRef<Path>>(self, path: P) -> Self {
        self.endpoint(Endpoint::NamedPipe(path.as_ref().to_path_buf()))
    }

    /// Resolve the endpoint used to connect to Watchman.
    ///
    /// Resolution prefers a configured endpoint, then the `WATCHMAN_SOCK`
    /// value captured by [`Connector::new`], an explicitly configured
    /// Watchman executable, and finally `watchman` found through `PATH`.
    pub async fn resolve_endpoint(&self) -> Result<Endpoint, Error> {
        if let Some(endpoint) = self.endpoint.as_ref().or(self.watchman_sock.as_ref()) {
            return Ok(endpoint.clone());
        }

        let watchman_path = self
            .watchman_cli_path
            .as_deref()
            .unwrap_or_else(|| Path::new("watchman"));

        let mut cmd = Command::new(watchman_path);
        cmd.args(["--output-encoding", "bser-v2", "get-sockname"]);

        #[cfg(windows)]
        cmd.creation_flags(winapi::um::winbase::CREATE_NO_WINDOW);

        let output = cmd
            .output()
            .await
            .map_err(|source| Error::ConnectionDiscovery {
                watchman_path: watchman_path.to_path_buf(),
                reason: format!("could not start Watchman CLI ({})", source.kind()),
                status: None,
                stderr: "".to_string(),
            })?;

        if !output.status.success() {
            return Err(Error::ConnectionDiscovery {
                watchman_path: watchman_path.to_path_buf(),
                reason: "watchman get-sockname exited unsuccessfully".to_string(),
                status: Some(output.status),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            });
        }

        let info =
            parse_discovery_response(&output.stdout).ok_or_else(|| Error::ConnectionDiscovery {
                watchman_path: watchman_path.to_path_buf(),
                reason: "watchman get-sockname emitted invalid protocol output".to_string(),
                status: Some(output.status),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            })?;

        let debug = format!("{:#?}", info);

        if let Some(message) = info.error {
            return Err(Error::WatchmanServerError {
                message,
                command: "get-sockname".into(),
            });
        }

        info.unix_domain
            .or(info.sockname)
            .map(endpoint_from_path)
            .ok_or_else(|| Error::MissingField {
                fieldname: "sockname",
                command: "get-sockname".into(),
                response: debug,
            })
    }

    /// Resolve a Unix domain socket path.
    ///
    /// This compatibility helper remains available for one client release.
    /// New code should use [`Connector::resolve_endpoint`].
    #[cfg(unix)]
    #[deprecated(
        since = "0.1.0",
        note = "use `Connector::resolve_endpoint` to support platform-native Watchman endpoints"
    )]
    pub async fn resolve_unix_domain_path(&self) -> Result<PathBuf, Error> {
        match self.resolve_endpoint().await? {
            Endpoint::UnixSocket(path) => Ok(path),
        }
    }

    pub async fn connect(&self) -> Result<Client, Error> {
        let endpoint = self.resolve_endpoint().await?;
        let stream = transport::connect(endpoint).await?;

        let (reader, writer) = tokio::io::split(stream);

        let (request_tx, request_rx) = tokio::sync::mpsc::channel(128);

        let mut task = ClientTask {
            writer,
            reader: FramedRead::new(reader, BserSplitter),
            request_rx,
            request_queue: VecDeque::new(),
            waiting_response: false,
            expecting_disconnect: false,
            subscriptions: HashMap::new(),
        };
        tokio::spawn(async move {
            // `ClientTask::run` delivers terminal failures to pending callers.
            // Library code must not write to a process-owned stderr stream.
            let _result = task.run().await;
        });

        let inner = Arc::new(Mutex::new(ClientInner { request_tx }));

        Ok(Client { inner })
    }
}

/// Discovery commands write a single BSER response to stdout. Treat all other
/// stdout bytes as a protocol violation: accepting a valid frame surrounded by
/// diagnostics would make endpoint discovery depend on incidental CLI output.
fn parse_discovery_response(stdout: &[u8]) -> Option<GetSockNameResponse> {
    let mut remaining = BytesMut::from(stdout);
    let mut splitter = BserSplitter;
    let frame = splitter.decode(&mut remaining).ok()??;

    if !remaining.is_empty() {
        return None;
    }

    serde_bser::from_slice(&frame).ok()
}

#[cfg(unix)]
fn endpoint_from_path(path: impl Into<PathBuf>) -> Endpoint {
    Endpoint::UnixSocket(path.into())
}

#[cfg(windows)]
fn endpoint_from_path(path: impl Into<PathBuf>) -> Endpoint {
    Endpoint::NamedPipe(path.into())
}

#[derive(Debug, Clone)]
pub struct CanonicalPath(PathBuf);

impl CanonicalPath {
    pub fn canonicalize<P: AsRef<Path>>(path: P) -> Result<Self, std::io::Error> {
        let path = std::fs::canonicalize(path)?;
        Ok(Self(Self::strip_unc_escape(path)))
    }

    pub fn with_canonicalized_path(path: PathBuf) -> Self {
        assert!(
            path.is_absolute(),
            "attempted to call \
             CanonicalPath::with_canonicalized_path on a non-canonical path! \
             You probably want to call CanonicalPath::canonicalize instead!"
        );
        Self(Self::strip_unc_escape(path))
    }

    #[cfg(windows)]
    #[inline]
    fn strip_unc_escape(path: PathBuf) -> PathBuf {
        match path.to_str() {
            Some(s) if s.starts_with("\\\\?\\") => PathBuf::from(&s[4..]),
            _ => path,
        }
    }

    #[cfg(unix)]
    #[inline]
    fn strip_unc_escape(path: PathBuf) -> PathBuf {
        path
    }

    pub fn into_path_buf(self) -> PathBuf {
        self.0
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedRoot {
    root: PathBuf,
    relative: Option<PathBuf>,
    watcher: String,
}

impl ResolvedRoot {
    pub fn watcher(&self) -> &str {
        self.watcher.as_str()
    }

    pub fn project_root(&self) -> &Path {
        &self.root
    }

    pub fn path(&self) -> PathBuf {
        if let Some(relative) = self.relative.as_ref() {
            self.root.join(relative)
        } else {
            self.root.clone()
        }
    }

    pub fn project_relative_path(&self) -> Option<&Path> {
        self.relative.as_ref().map(PathBuf::as_ref)
    }
}

struct SendRequest {
    buf: Vec<u8>,
    expects_disconnect: bool,
    tx: tokio::sync::oneshot::Sender<Result<Bytes, String>>,
}

impl SendRequest {
    fn respond(self, result: Result<Bytes, String>) {
        let _ = self.tx.send(result);
    }
}

enum SubscriptionNotification {
    Pdu(Bytes),
    Canceled,
}

struct SubscriptionChannel {
    tx: Sender<SubscriptionNotification>,
    terminal: tokio::sync::mpsc::OwnedPermit<SubscriptionNotification>,
}

enum TaskItem {
    QueueRequest(SendRequest),
    RegisterSubscription(String, Sender<SubscriptionNotification>),
    RemoveSubscription(String),
}

pub(crate) struct BserSplitter;

impl Decoder for BserSplitter {
    type Item = Bytes;
    type Error = TaskError;

    fn decode(&mut self, buf: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

        if buf.len() > MAX_FRAME_BYTES {
            return Err(TaskError::FrameTooLarge);
        }
        let mut bunser = Bunser::new(SliceRead::new(buf.as_ref()));

        let pdu = match bunser.read_pdu() {
            Ok(pdu) => pdu,
            Err(source) => {
                const BUF_SIZE: usize = 16;

                let missing = BUF_SIZE.saturating_sub(buf.len());

                if missing > 0 {
                    buf.reserve(missing);
                    return Ok(None);
                }

                return Err(TaskError::Deserialize {
                    source: source.into(),
                    data: buf.to_vec(),
                });
            }
        };

        let total_size = (pdu.start + pdu.len) as usize;

        if total_size > MAX_FRAME_BYTES {
            return Err(TaskError::FrameTooLarge);
        }

        let missing = total_size.saturating_sub(buf.len());
        if missing > 0 {
            buf.reserve(missing);
            return Ok(None);
        }

        let ret = buf.split_to(total_size);
        Ok(Some(ret.freeze()))
    }
}

#[derive(Clone)]
pub struct Client {
    inner: Arc<Mutex<ClientInner>>,
}

struct ClientTask {
    writer: tokio::io::WriteHalf<Box<dyn ReadWriteStream>>,
    reader: FramedRead<tokio::io::ReadHalf<Box<dyn ReadWriteStream>>, BserSplitter>,
    request_rx: Receiver<TaskItem>,
    request_queue: VecDeque<SendRequest>,
    waiting_response: bool,
    expecting_disconnect: bool,
    subscriptions: HashMap<String, SubscriptionChannel>,
}

impl Drop for ClientTask {
    fn drop(&mut self) {
        self.fail_all(&TaskError::Shutdown)
    }
}

impl ClientTask {
    async fn run(&mut self) -> Result<(), TaskError> {
        match self.run_loop().await {
            Err(err) => {
                self.fail_all(&err);
                Err(err)
            }
            ok => ok,
        }
    }

    async fn run_loop(&mut self) -> Result<(), TaskError> {
        loop {
            futures::select_biased! {
                pdu = self.reader.next().fuse() => {
                    match pdu {
                        Some(pdu) => self.process_pdu(pdu?).await?,
                        None if !self.waiting_response && self.request_queue.is_empty() => {
                            return Ok(())
                        }
                        None => return Err(TaskError::Eof),
                    }
                }
                task = self.request_rx.recv().fuse() => {
                    match task {
                        Some(TaskItem::QueueRequest(request)) => self.queue_request(request).await?,
                        Some(TaskItem::RegisterSubscription(name, tx)) => {
                            self.register_subscription(name, tx).await
                        }
                        Some(TaskItem::RemoveSubscription(name)) => {
                            self.subscriptions.remove(&name);
                        }
                        None => {
                            if let Err(err) = self.writer.shutdown().await {
                                if !matches!(
                                    err.kind(),
                                    std::io::ErrorKind::NotConnected
                                        | std::io::ErrorKind::BrokenPipe
                                        | std::io::ErrorKind::ConnectionReset
                                ) {
                                    return Err(err.into());
                                }
                            }
                            break;
                        }
                    }
                }
            }
        }

        Ok(())
    }

    async fn register_subscription(&mut self, name: String, tx: Sender<SubscriptionNotification>) {
        let Ok(terminal) = tx.clone().reserve_owned().await else {
            return;
        };
        self.subscriptions
            .insert(name, SubscriptionChannel { tx, terminal });
    }

    fn fail_all(&mut self, err: &TaskError) {
        while let Some(request) = self.request_queue.pop_front() {
            request.respond(Err(err.to_string()));
        }
        for (_, subscription) in self.subscriptions.drain() {
            subscription
                .terminal
                .send(SubscriptionNotification::Canceled);
        }
    }

    async fn send_next_request(&mut self) -> Result<(), TaskError> {
        if !self.waiting_response && !self.request_queue.is_empty() {
            match self
                .writer
                .write_all(&self.request_queue.front().expect("not empty").buf)
                .await
            {
                Err(err) => {
                    return Err(err.into());
                }
                Ok(_) => self.waiting_response = true,
            }
        }
        Ok(())
    }

    async fn queue_request(&mut self, request: SendRequest) -> Result<(), TaskError> {
        self.request_queue.push_back(request);
        self.send_next_request().await?;
        Ok(())
    }

    async fn process_pdu(&mut self, pdu: Bytes) -> Result<(), TaskError> {
        use serde::Deserialize;
        #[derive(Deserialize, Debug)]
        pub struct Unilateral {
            #[allow(unused)]
            pub unilateral: bool,
            pub subscription: String,
            #[serde(default)]
            pub canceled: bool,
        }

        if let Ok(unilateral) = bunser::<Unilateral>(&pdu) {
            if unilateral.canceled {
                if let Some(subscription) = self.subscriptions.remove(&unilateral.subscription) {
                    subscription
                        .terminal
                        .send(SubscriptionNotification::Canceled);
                }
            } else if let Some(subscription) = self.subscriptions.get_mut(&unilateral.subscription)
            {
                match subscription.tx.try_send(SubscriptionNotification::Pdu(pdu)) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) => {
                        let subscription = self
                            .subscriptions
                            .remove(&unilateral.subscription)
                            .expect("subscription remains registered");
                        subscription
                            .terminal
                            .send(SubscriptionNotification::Canceled);
                    }
                    Err(TrySendError::Closed(_)) => {
                        self.subscriptions.remove(&unilateral.subscription);
                    }
                }
            }
        } else if self.waiting_response {
            let request = self
                .request_queue
                .pop_front()
                .expect("waiting_response is only true when request_queue is not empty");
            self.waiting_response = false;
            self.expecting_disconnect = request.expects_disconnect;

            request.respond(Ok(pdu));
        } else {
            return Ok(());
        }

        self.send_next_request().await?;
        Ok(())
    }
}

pub(crate) fn bunser<T>(buf: &[u8]) -> Result<T, Error>
where
    T: serde::de::DeserializeOwned,
{
    let response: T = serde_bser::from_slice(buf).map_err(|source| Error::Deserialize {
        source: source.into(),
        data: buf.to_vec(),
    })?;
    Ok(response)
}

struct ClientInner {
    request_tx: Sender<TaskItem>,
}

impl ClientInner {
    pub(crate) async fn generic_request<Request, Response>(
        &mut self,
        request: Request,
    ) -> Result<Response, Error>
    where
        Request: serde::Serialize + std::fmt::Debug,
        Response: serde::de::DeserializeOwned + 'static,
    {
        let mut request_data = vec![];
        serde_bser::ser::serialize(&mut request_data, &request).map_err(|source| {
            Error::Serialize {
                source: source.into(),
            }
        })?;
        let expects_disconnect = request_expects_disconnect(&request_data);

        let (tx, rx) = tokio::sync::oneshot::channel();
        self.request_tx
            .send(TaskItem::QueueRequest(SendRequest {
                buf: request_data,
                expects_disconnect,
                tx,
            }))
            .await
            .map_err(|_| ConnectionLost::ClientTaskExited)?;

        let pdu_data = rx
            .await
            .map_err(|_| ConnectionLost::ClientTaskExited)?
            .map_err(ConnectionLost::Error)?;

        use serde::Deserialize;
        #[derive(Deserialize, Debug)]
        struct MaybeError {
            #[serde(default)]
            error: Option<String>,
        }

        if std::any::TypeId::of::<Response>() != std::any::TypeId::of::<Value>() {
            let maybe_err: MaybeError = bunser(&pdu_data)?;
            if let Some(message) = maybe_err.error {
                return Err(Error::WatchmanServerError {
                    message,
                    command: format!("{:#?}", request),
                });
            }
        }

        let response: Response = bunser(&pdu_data)?;
        Ok(response)
    }
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum SubscriptionData<F>
where
    F: serde::de::DeserializeOwned + std::fmt::Debug + Clone + QueryFieldList,
{
    Canceled,
    FilesChanged(QueryResult<F>),
    StateEnter {
        state_name: String,
        metadata: Option<Value>,
    },
    StateLeave {
        state_name: String,
        metadata: Option<Value>,
    },
}

pub struct Subscription<F>
where
    F: serde::de::DeserializeOwned + std::fmt::Debug + Clone + QueryFieldList,
{
    name: String,
    inner: Arc<Mutex<ClientInner>>,
    root: ResolvedRoot,
    responses: Receiver<SubscriptionNotification>,
    canceled: bool,
    _phantom: PhantomData<F>,
}

impl<F> Subscription<F>
where
    F: serde::de::DeserializeOwned + std::fmt::Debug + Clone + QueryFieldList,
{
    pub fn name(&self) -> &str {
        &self.name
    }

    #[allow(clippy::should_implement_trait)]
    pub async fn next(&mut self) -> Result<SubscriptionData<F>, Error> {
        let msg = self
            .responses
            .recv()
            .await
            .ok_or(ConnectionLost::ClientTaskExited)?;

        match msg {
            SubscriptionNotification::Pdu(pdu) => {
                let response: QueryResult<F> = bunser(&pdu)?;

                if let Some(state_name) = response.state_enter {
                    Ok(SubscriptionData::StateEnter {
                        state_name,
                        metadata: response.state_metadata,
                    })
                } else if let Some(state_name) = response.state_leave {
                    Ok(SubscriptionData::StateLeave {
                        state_name,
                        metadata: response.state_metadata,
                    })
                } else {
                    Ok(SubscriptionData::FilesChanged(response))
                }
            }
            SubscriptionNotification::Canceled => {
                self.responses.close();
                self.canceled = true;
                Ok(SubscriptionData::Canceled)
            }
        }
    }

    pub async fn cancel(self) -> Result<(), Error> {
        if self.canceled {
            return Ok(());
        }
        let mut inner = self.inner.lock().await;
        let _: UnsubscribeResponse = inner
            .generic_request(Unsubscribe("unsubscribe", self.root.root, self.name))
            .await?;
        Ok(())
    }
}

impl Client {
    #[doc(hidden)]
    pub async fn generic_request<Request, Response>(
        &self,
        request: Request,
    ) -> Result<Response, Error>
    where
        Request: serde::Serialize + std::fmt::Debug,
        Response: serde::de::DeserializeOwned + 'static,
    {
        let mut inner = self.inner.lock().await;
        let response: Response = inner.generic_request(request).await?;
        Ok(response)
    }

    pub async fn version(&self) -> Result<GetVersionResponse, Error> {
        self.generic_request(&["version"]).await
    }

    pub async fn watch_list(&self) -> Result<WatchListResponse, Error> {
        self.generic_request(&["watch-list"]).await
    }

    pub async fn state_enter(
        &self,
        root: &ResolvedRoot,
        state_name: &str,
        sync_timeout: SyncTimeout,
        metadata: Option<Value>,
    ) -> Result<(), Error> {
        let request = StateEnterLeaveRequest(
            "state-enter",
            root.root.clone(),
            StateEnterLeaveParams {
                name: state_name,
                metadata,
                sync_timeout,
            },
        );

        let _response: StateEnterLeaveResponse = self.generic_request(request).await?;
        Ok(())
    }

    pub async fn state_leave(
        &self,
        root: &ResolvedRoot,
        state_name: &str,
        sync_timeout: SyncTimeout,
        metadata: Option<Value>,
    ) -> Result<(), Error> {
        let request = StateEnterLeaveRequest(
            "state-leave",
            root.root.clone(),
            StateEnterLeaveParams {
                name: state_name,
                metadata,
                sync_timeout,
            },
        );

        let _response: StateEnterLeaveResponse = self.generic_request(request).await?;
        Ok(())
    }

    pub async fn resolve_root(&self, path: CanonicalPath) -> Result<ResolvedRoot, Error> {
        let response: WatchProjectResponse = self
            .generic_request(WatchProjectRequest("watch-project", path.0.clone()))
            .await?;

        Ok(ResolvedRoot {
            root: response.watch,
            relative: response.relative_path,
            watcher: response.watcher,
        })
    }

    pub async fn query<F>(
        &self,
        root: &ResolvedRoot,
        query: QueryRequestCommon,
    ) -> Result<QueryResult<F>, Error>
    where
        F: serde::de::DeserializeOwned + std::fmt::Debug + Clone + QueryFieldList + 'static,
    {
        let query = QueryRequest(
            "query",
            root.root.clone(),
            QueryRequestCommon {
                relative_root: root.relative.clone(),
                fields: F::field_list(),
                ..query
            },
        );

        let response: QueryResult<F> = self.generic_request(query.clone()).await?;

        Ok(response)
    }

    pub async fn subscribe<F>(
        &self,
        root: &ResolvedRoot,
        query: SubscribeRequest,
    ) -> Result<(Subscription<F>, SubscribeResponse), Error>
    where
        F: serde::de::DeserializeOwned + std::fmt::Debug + Clone + QueryFieldList,
    {
        let name = format!(
            "sub-[{}]-{}",
            std::env::args()
                .next()
                .unwrap_or_else(|| "<no-argv-0>".to_string()),
            SUB_ID.fetch_add(1, Ordering::Relaxed)
        );

        let query = SubscribeCommand(
            "subscribe",
            root.root.clone(),
            name.clone(),
            SubscribeRequest {
                relative_root: root.relative.clone(),
                fields: F::field_list(),
                ..query
            },
        );

        let (tx, responses) = tokio::sync::mpsc::channel(SUBSCRIPTION_CHANNEL_CAPACITY);

        {
            let inner = self.inner.lock().await;
            inner
                .request_tx
                .send(TaskItem::RegisterSubscription(name.clone(), tx))
                .await
                .map_err(|_| ConnectionLost::ClientTaskExited)?;
        }

        let subscription = Subscription::<F> {
            name,
            inner: Arc::clone(&self.inner),
            root: root.clone(),
            responses,
            canceled: false,
            _phantom: PhantomData,
        };

        let response: SubscribeResponse = match self.generic_request(query).await {
            Ok(response) => response,
            Err(error) => {
                let inner = self.inner.lock().await;
                let _ignored = inner
                    .request_tx
                    .send(TaskItem::RemoveSubscription(subscription.name.clone()))
                    .await;
                return Err(error);
            }
        };

        Ok((subscription, response))
    }

    pub async fn glob(&self, root: &ResolvedRoot, globs: &[&str]) -> Result<Vec<PathBuf>, Error> {
        let response: QueryResult<NameOnly> = self
            .query(
                root,
                QueryRequestCommon {
                    relative_root: root.relative.clone(),
                    glob: Some(globs.iter().map(|&s| s.to_string()).collect()),
                    ..Default::default()
                },
            )
            .await?;
        Ok(response
            .files
            .unwrap_or_default()
            .into_iter()
            .map(|f| f.name.into_inner())
            .collect())
    }

    pub async fn clock(
        &self,
        root: &ResolvedRoot,
        sync_timeout: SyncTimeout,
    ) -> Result<ClockSpec, Error> {
        let response: ClockResponse = self
            .generic_request(ClockRequest(
                "clock",
                root.root.clone(),
                ClockRequestParams { sync_timeout },
            ))
            .await?;
        Ok(response.clock)
    }

    pub async fn get_config(&self, root: &ResolvedRoot) -> Result<WatchmanConfig, Error> {
        let response: GetConfigResponse = self
            .generic_request(GetConfigRequest("get-config", root.root.clone()))
            .await?;
        Ok(response.config)
    }

    pub async fn register_trigger(
        &self,
        root: &ResolvedRoot,
        request: TriggerRequest,
    ) -> Result<TriggerResponse, Error> {
        let response: TriggerResponse = self
            .generic_request(TriggerCommand("trigger", root.root.clone(), request))
            .await?;
        Ok(response)
    }

    pub async fn remove_trigger(
        &self,
        root: &ResolvedRoot,
        name: &str,
    ) -> Result<TriggerDelResponse, Error> {
        let response: TriggerDelResponse = self
            .generic_request(TriggerDelCommand(
                "trigger-del",
                root.root.clone(),
                name.into(),
            ))
            .await?;
        Ok(response)
    }

    pub async fn list_triggers(&self, root: &ResolvedRoot) -> Result<TriggerListResponse, Error> {
        let response: TriggerListResponse = self
            .generic_request(TriggerListCommand("trigger-list", root.root.clone()))
            .await?;
        Ok(response)
    }

    pub async fn get_asserted_states(
        &self,
        root: &ResolvedRoot,
    ) -> Result<GetAssertedStatesResponse, Error> {
        let request = GetAssertedStatesRequest("debug-get-asserted-states", root.root.clone());

        let response: GetAssertedStatesResponse = self.generic_request(request).await?;
        Ok(response)
    }
}

fn request_expects_disconnect(request_data: &[u8]) -> bool {
    match serde_bser::from_slice::<Value>(request_data) {
        Ok(Value::Array(values)) => {
            matches!(
                values.first(),
                Some(Value::ByteString(command)) if command.as_ref() == COMMAND_SHUTDOWN_SERVER.as_bytes()
            ) || matches!(
                values.first(),
                Some(Value::Utf8String(command)) if command == COMMAND_SHUTDOWN_SERVER
            )
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use futures::stream;
    use futures::stream::TryStreamExt;
    use serde::Deserialize;
    use serde::Serialize;
    use tokio::io::duplex;
    use tokio_util::io::StreamReader;

    use super::*;

    #[derive(Serialize, Deserialize, PartialEq, Debug)]
    struct TestStruct {
        value: i32,
    }

    #[cfg(unix)]
    #[test]
    fn connection_builder_paths() {
        let builder = Connector::new().unix_domain_socket("/some/path");
        assert_eq!(
            builder.endpoint,
            Some(Endpoint::UnixSocket(PathBuf::from("/some/path")))
        );
    }

    #[tokio::test]
    async fn test_decoder() {
        async fn read_bser(buf: &[u8], chunk_size: usize) -> Vec<TestStruct> {
            let chunks = buf
                .chunks(chunk_size)
                .map(|c| Result::<_, io::Error>::Ok(Bytes::copy_from_slice(c)));

            let reader = StreamReader::new(stream::iter(chunks));

            FramedRead::new(reader, BserSplitter)
                .map_err(TaskError::from)
                .and_then(|bytes| async move {
                    Ok(serde_bser::from_slice::<TestStruct>(&bytes).unwrap())
                })
                .try_collect()
                .await
                .unwrap()
        }

        let msgs = vec![
            TestStruct { value: 1 },
            TestStruct { value: 2 },
            TestStruct { value: 3 },
        ];

        let mut buf = vec![];

        for msg in &msgs {
            serde_bser::ser::serialize(&mut buf, msg).expect("Failed to write to a Vec");
        }

        assert_eq!(msgs, read_bser(&buf, 1).await);
        assert_eq!(msgs, read_bser(&buf, 2).await);
        assert_eq!(msgs, read_bser(&buf, 10).await);
        assert_eq!(msgs, read_bser(&buf, buf.len()).await);
    }

    #[test]
    fn test_decoder_err() {
        let mut bytes = BytesMut::new();

        bytes.extend_from_slice(&[0; 10]);
        let r1 = BserSplitter.decode(&mut bytes);
        assert!(r1.is_ok());
        assert!(r1.unwrap().is_none());

        bytes.extend_from_slice(&[0; 10]);
        let r1 = BserSplitter.decode(&mut bytes);
        assert!(r1.is_err());
    }

    #[test]
    fn decoder_rejects_oversized_frames_before_reserving_memory() {
        let mut bytes = BytesMut::from(vec![0_u8; 16 * 1024 * 1024 + 1].as_slice());
        assert!(matches!(
            BserSplitter.decode(&mut bytes),
            Err(TaskError::FrameTooLarge)
        ));
    }

    #[tokio::test]
    async fn cancel_after_server_cancellation_does_not_send_unsubscribe() {
        let (request_tx, mut request_rx) = tokio::sync::mpsc::channel(1);
        let (_notification_tx, notification_rx) = tokio::sync::mpsc::channel(1);
        let subscription = Subscription::<NameOnly> {
            name: "already-canceled".to_owned(),
            inner: Arc::new(Mutex::new(ClientInner { request_tx })),
            root: ResolvedRoot {
                root: PathBuf::from("/root"),
                relative: None,
                watcher: "test".to_owned(),
            },
            responses: notification_rx,
            canceled: true,
            _phantom: PhantomData,
        };
        subscription
            .cancel()
            .await
            .expect("cancellation is idempotent");
        assert!(request_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn subscription_overflow_cancels_after_accepted_notifications_drain() {
        let (stream, _peer) = duplex(64);
        let stream: Box<dyn ReadWriteStream> = Box::new(stream);
        let (reader, writer) = tokio::io::split(stream);
        let (request_tx, request_rx) = tokio::sync::mpsc::channel(1);
        let mut task = ClientTask {
            writer,
            reader: FramedRead::new(reader, BserSplitter),
            request_rx,
            request_queue: VecDeque::new(),
            waiting_response: false,
            expecting_disconnect: false,
            subscriptions: HashMap::new(),
        };

        let (notification_tx, notification_rx) =
            tokio::sync::mpsc::channel(SUBSCRIPTION_CHANNEL_CAPACITY);
        task.register_subscription("sub".to_owned(), notification_tx)
            .await;
        let mut subscription = Subscription::<NameOnly> {
            name: "sub".to_owned(),
            inner: Arc::new(Mutex::new(ClientInner { request_tx })),
            root: ResolvedRoot {
                root: PathBuf::from("/root"),
                relative: None,
                watcher: "test".to_owned(),
            },
            responses: notification_rx,
            canceled: false,
            _phantom: PhantomData,
        };

        let pdu = serde_bser::ser::serialize(
            Vec::new(),
            serde_json::json!({
                "version": "0.1.0",
                "subscription": "sub",
                "unilateral": true,
                "clock": "c:1:1",
                "files": [],
            }),
        )
        .expect("serialize subscription notification");
        for _ in 0..=MAX_PENDING_SUBSCRIPTION_DATA {
            task.process_pdu(Bytes::from(pdu.clone()))
                .await
                .expect("process subscription notification");
        }
        assert!(task.subscriptions.is_empty());

        for _ in 0..MAX_PENDING_SUBSCRIPTION_DATA {
            assert!(matches!(
                subscription.next().await.expect("accepted notification"),
                SubscriptionData::FilesChanged(_)
            ));
        }
        assert!(matches!(
            subscription.next().await.expect("overflow cancellation"),
            SubscriptionData::Canceled
        ));
    }

    #[test]
    fn test_bounds() {
        fn assert_bounds<T: std::error::Error + Sync + Send + 'static>() {}
        assert_bounds::<Error>();
        assert_bounds::<TaskError>();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resolve_endpoint_prefers_unix_domain_field() {
        let unique = format!(
            "watchman-client-discovery-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&dir).unwrap();

        let script = dir.join("watchman-discovery");
        let args_log = dir.join("args.log");
        let payload = serde_bser::ser::serialize(
            Vec::new(),
            serde_json::json!({
                "version": "<version>",
                "sockname": "/tmp/legacy.sock",
                "unix_domain": "/tmp/preferred.sock",
            }),
        )
        .unwrap();
        let mut payload_hex = String::with_capacity(payload.len() * 2);
        for byte in &payload {
            use std::fmt::Write;

            let _ = write!(&mut payload_hex, "{byte:02x}");
        }

        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\n' \"$*\" > \"{}\"\npython3 - <<'PY'\nimport sys\nsys.stdout.buffer.write(bytes.fromhex('{}'))\nPY\n",
                args_log.display(),
                payload_hex,
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let mut perms = std::fs::metadata(&script).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script, perms).unwrap();
        }

        let endpoint = Connector::new()
            .watchman_cli_path(&script)
            .resolve_endpoint()
            .await
            .unwrap();

        assert_eq!(
            endpoint,
            Endpoint::UnixSocket(PathBuf::from("/tmp/preferred.sock"))
        );
        assert_eq!(
            std::fs::read_to_string(&args_log).unwrap().trim(),
            "--output-encoding bser-v2 get-sockname"
        );

        let _ = std::fs::remove_file(&script);
        let _ = std::fs::remove_file(&args_log);
        let _ = std::fs::remove_dir(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resolve_endpoint_reports_non_zero_get_sockname_exit() {
        let unique = format!(
            "watchman-client-discovery-error-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&dir).unwrap();

        let script = dir.join("watchman-discovery");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf 'boom on stderr\\n' >&2\nexit 3\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let mut perms = std::fs::metadata(&script).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script, perms).unwrap();
        }

        let err = Connector::new()
            .watchman_cli_path(&script)
            .resolve_endpoint()
            .await
            .expect_err("non-zero get-sockname exit should fail discovery");

        match err {
            Error::ConnectionDiscovery {
                reason,
                status,
                stderr,
                ..
            } => {
                assert_eq!(stderr, "boom on stderr\n");
                assert!(
                    reason.contains("exited unsuccessfully"),
                    "unexpected reason: {reason}"
                );
                assert_eq!(status.and_then(|status| status.code()), Some(3));
            }
            other => panic!("expected ConnectionDiscovery error, got {other:?}"),
        }

        let _ = std::fs::remove_file(&script);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn request_expects_disconnect_for_shutdown_server() {
        let mut shutdown_request = vec![];
        serde_bser::ser::serialize(&mut shutdown_request, ["shutdown-server"])
            .expect("serialize shutdown request");
        assert!(request_expects_disconnect(&shutdown_request));

        let mut version_request = vec![];
        serde_bser::ser::serialize(&mut version_request, ["version"])
            .expect("serialize version request");
        assert!(!request_expects_disconnect(&version_request));
    }

    #[tokio::test]
    async fn client_task_exits_cleanly_when_idle_connection_closes_after_client_drop() {
        let (stream, peer) = duplex(64);
        let stream: Box<dyn ReadWriteStream> = Box::new(stream);
        let (reader, writer) = tokio::io::split(stream);
        let (request_tx, request_rx) = tokio::sync::mpsc::channel(1);

        let mut task = ClientTask {
            writer,
            reader: FramedRead::new(reader, BserSplitter),
            request_rx,
            request_queue: VecDeque::new(),
            waiting_response: false,
            expecting_disconnect: false,
            subscriptions: HashMap::new(),
        };

        drop(request_tx);
        drop(peer);

        task.run().await.expect(
            "idle EOF after all client handles are dropped should be treated as a clean shutdown",
        );
    }

    #[tokio::test]
    async fn client_task_exits_cleanly_when_idle_server_closes_connection() {
        let (stream, peer) = duplex(64);
        let stream: Box<dyn ReadWriteStream> = Box::new(stream);
        let (reader, writer) = tokio::io::split(stream);
        let (_request_tx, request_rx) = tokio::sync::mpsc::channel(1);

        let mut task = ClientTask {
            writer,
            reader: FramedRead::new(reader, BserSplitter),
            request_rx,
            request_queue: VecDeque::new(),
            waiting_response: false,
            expecting_disconnect: false,
            subscriptions: HashMap::new(),
        };

        drop(peer);

        task.run().await.expect(
            "idle EOF after the server closes a completed connection should be treated as clean",
        );
    }
}
</file>

<file path="docs/getting-started.md">
# Getting started

## Prerequisites

- Stable Rust.
- `cargo`.
- Optional: `mise`, which pins this repo to Rust `stable` via `mise.toml`.

The daemon and client use Unix domain sockets on Unix and named pipes on Windows. `watchman_client::Connector` falls back to `watchman --output-encoding bser-v2 get-sockname`, and the same Rust `watchman` binary now serves that discovery flow once a daemon has published its endpoint.

## Install and build

If you want a released binary instead of building from source, the release workflow publishes `watchman` archives and a Homebrew formula from `.goreleaser.yaml` into `aaronflorey/homebrew-tap`.

If you want the binaries on your `PATH` from this checkout, install them with Cargo:

```sh
cargo install --path crates/watchman
cargo install --path crates/unison-fsmonitor
```

If you just want to build the workspace locally:

From the repository root:

```sh
mise exec -- cargo build --workspace
```

Without `mise`:

```sh
cargo build --workspace
```

## First successful run

Start the daemon in the foreground. Without `--unix-listener-path`, it binds the default per-user runtime socket (`$XDG_RUNTIME_DIR/watchman-<euid>.sock`):

```sh
watchman --foreground
```

To use an explicit socket path instead, pass `--unix-listener-path`:

```sh
watchman --foreground --unix-listener-path=/tmp/watchman-rs.sock
```

In another shell, point client commands at that socket:

```sh
watchman audit --socket=/tmp/watchman-rs.sock /path/to/repo
```

`watchman diag --socket=/tmp/watchman-rs.sock` collects shareable diagnostics
from the same binary as the daemon. For request-style compatibility commands
such as `watchman get-sockname`, the client will reuse that published socket
path and auto-spawn a background daemon if discovery is missing unless
`--no-spawn` is passed.

## Use with Unison

Install `unison-fsmonitor` on every machine where Unison hosts a local
replica. Put it beside `unison` or on `PATH`; Unison falls back from a
versioned helper name to the generic `unison-fsmonitor` binary.

The helper writes only V1 protocol messages to stdout and diagnostics to
stderr. Its first `START` prefers Watchman (`WATCHMAN_SOCK`,
`UNISON_FSMONITOR_WATCHMAN`, sibling `watchman`, then `PATH`) and falls back
to native recursive notifications only before a backend is active. Set
`UNISON_FSMONITOR_BACKEND=watchman` or `notify` to require a backend.

For a bounded verification, run
`unison /path/to/a /path/to/b -batch -repeat watch`, modify a file, and
confirm it synchronizes without restarting Unison.

## Verify the setup

Run the workspace checks used by CI:

```sh
mise exec -- cargo test --workspace
```

If you are not using `mise`:

```sh
cargo test --workspace
```

## Common next steps

- Read [Configuration](configuration.md) before changing startup or root-admission behavior.
- Read [CLI reference](cli.md) if you want to use `watchman audit` or `watchman diag` directly.
- Read [API reference](api.md) if you want to embed the client or BSER crate in another Rust project.
</file>

<file path="crates/watchman/src/view.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::cookie_sync::CookieSync;
use crate::state::{ClockState, ParsedClock, RecrawlInfo, parse_clock};
use crate::watcher::{FileChange, FileChangeKind, WatcherOutcome};

pub trait QueryableView: Send + Sync {
    fn name(&self) -> &str;
    fn wait_until_ready(&self);
    fn current_clock_string(&self) -> String;
    fn current_tick(&self) -> u64;
    fn is_fresh_instance(&self) -> bool;
    fn recrawl_info(&self) -> Option<RecrawlInfo>;
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileRecord {
    pub path: PathBuf,
    pub exists: bool,
    pub created_tick: u64,
    pub observed_tick: u64,
    pub created_timestamp: i64,
    pub observed_timestamp: i64,
}

#[derive(Clone, Debug)]
pub struct QuerySnapshot {
    pub root_path: PathBuf,
    pub current_clock: String,
    pub clock_prefix: String,
    pub is_fresh_instance: bool,
    pub since_tick: Option<u64>,
    pub files: Vec<FileRecord>,
    pub expensive_field_caches: Arc<RootScopedExpensiveFieldCaches>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ExpensiveFieldCacheKey {
    pub path: PathBuf,
    pub file_size: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: i64,
    pub ctime_sec: i64,
    pub ctime_nsec: i64,
}

impl ExpensiveFieldCacheKey {
    pub fn from_metadata(path: PathBuf, metadata: &std::fs::Metadata) -> Self {
        Self {
            path,
            file_size: metadata.len(),
            mtime_sec: metadata.mtime(),
            mtime_nsec: metadata.mtime_nsec(),
            ctime_sec: metadata.ctime(),
            ctime_nsec: metadata.ctime_nsec(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ExpensiveFieldCacheStats {
    pub items: usize,
    pub max_items: usize,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
}

#[derive(Debug)]
struct BoundedCache<V> {
    max_items: usize,
    entries: HashMap<ExpensiveFieldCacheKey, V>,
    usage_order: VecDeque<ExpensiveFieldCacheKey>,
    hits: u64,
    misses: u64,
    evictions: u64,
}

impl<V> BoundedCache<V> {
    fn new(max_items: usize) -> Self {
        Self {
            max_items,
            entries: HashMap::new(),
            usage_order: VecDeque::new(),
            hits: 0,
            misses: 0,
            evictions: 0,
        }
    }

    fn record_miss(&mut self) {
        self.misses = self.misses.saturating_add(1);
    }

    fn insert(&mut self, key: ExpensiveFieldCacheKey, value: V) {
        if self.max_items == 0 {
            return;
        }
        self.touch(&key);
        self.entries.insert(key, value);
        while self.entries.len() > self.max_items {
            let Some(oldest) = self.usage_order.pop_front() else {
                break;
            };
            if self.entries.remove(&oldest).is_some() {
                self.evictions = self.evictions.saturating_add(1);
            }
        }
    }

    fn stats(&self) -> ExpensiveFieldCacheStats {
        ExpensiveFieldCacheStats {
            items: self.entries.len(),
            max_items: self.max_items,
            hits: self.hits,
            misses: self.misses,
            evictions: self.evictions,
        }
    }

    fn touch(&mut self, key: &ExpensiveFieldCacheKey) {
        self.usage_order.retain(|existing| existing != key);
        self.usage_order.push_back(key.clone());
    }
}

impl<V: Clone> BoundedCache<V> {
    fn get(&mut self, key: &ExpensiveFieldCacheKey) -> Option<V> {
        if let Some(value) = self.entries.get(key).cloned() {
            self.hits = self.hits.saturating_add(1);
            self.touch(key);
            return Some(value);
        }
        self.record_miss();
        None
    }
}

#[derive(Debug)]
struct RootScopedExpensiveFieldCacheState {
    sha1hex: BoundedCache<Value>,
    symlink_target: BoundedCache<Value>,
}

#[derive(Debug)]
pub struct RootScopedExpensiveFieldCaches {
    state: Mutex<RootScopedExpensiveFieldCacheState>,
}

impl RootScopedExpensiveFieldCaches {
    pub fn new(sha1hex_max_items: usize, symlink_target_max_items: usize) -> Self {
        Self {
            state: Mutex::new(RootScopedExpensiveFieldCacheState {
                sha1hex: BoundedCache::new(sha1hex_max_items),
                symlink_target: BoundedCache::new(symlink_target_max_items),
            }),
        }
    }

    pub fn get_sha1hex(&self, key: &ExpensiveFieldCacheKey) -> Option<Value> {
        self.state
            .lock()
            .expect("expensive field cache lock poisoned")
            .sha1hex
            .get(key)
    }

    pub fn get_symlink_target(&self, key: &ExpensiveFieldCacheKey) -> Option<Value> {
        self.state
            .lock()
            .expect("expensive field cache lock poisoned")
            .symlink_target
            .get(key)
    }

    pub fn record_sha1hex_miss(&self) {
        self.state
            .lock()
            .expect("expensive field cache lock poisoned")
            .sha1hex
            .record_miss();
    }

    pub fn record_symlink_target_miss(&self) {
        self.state
            .lock()
            .expect("expensive field cache lock poisoned")
            .symlink_target
            .record_miss();
    }

    pub fn insert_sha1hex(&self, key: ExpensiveFieldCacheKey, value: Value) {
        self.state
            .lock()
            .expect("expensive field cache lock poisoned")
            .sha1hex
            .insert(key, value);
    }

    pub fn insert_symlink_target(&self, key: ExpensiveFieldCacheKey, value: Value) {
        self.state
            .lock()
            .expect("expensive field cache lock poisoned")
            .symlink_target
            .insert(key, value);
    }

    pub fn sha1hex_stats(&self) -> ExpensiveFieldCacheStats {
        self.state
            .lock()
            .expect("expensive field cache lock poisoned")
            .sha1hex
            .stats()
    }

    pub fn symlink_target_stats(&self) -> ExpensiveFieldCacheStats {
        self.state
            .lock()
            .expect("expensive field cache lock poisoned")
            .symlink_target
            .stats()
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct IgnoreRules {
    ignored_dirs: Vec<PathBuf>,
    ignored_vcs_dirs: Vec<PathBuf>,
}

impl IgnoreRules {
    pub fn new(ignored_dirs: Vec<PathBuf>, ignored_vcs_dirs: Vec<PathBuf>) -> Self {
        Self {
            ignored_dirs,
            ignored_vcs_dirs,
        }
    }

    fn ignores_path(&self, path: &Path) -> bool {
        self.ignored_dirs
            .iter()
            .any(|ignored| path.starts_with(ignored))
            || self
                .ignored_vcs_dirs
                .iter()
                .any(|ignored| path.starts_with(ignored) && component_count(path) > 2)
    }

    fn includes_directory_entry(&self, path: &Path) -> bool {
        !self
            .ignored_dirs
            .iter()
            .any(|ignored| path.starts_with(ignored))
            && !self
                .ignored_vcs_dirs
                .iter()
                .any(|ignored| path.starts_with(ignored) && component_count(path) > 2)
    }

    fn should_recurse_into_dir(&self, path: &Path) -> bool {
        !self
            .ignored_dirs
            .iter()
            .any(|ignored| path.starts_with(ignored))
            && !self
                .ignored_vcs_dirs
                .iter()
                .any(|ignored| path.starts_with(ignored) && component_count(path) >= 2)
    }
}

#[derive(Debug)]
struct ViewState {
    clock: ClockState,
    files: BTreeMap<PathBuf, FileRecord>,
    pending: Vec<FileChange>,
    cursors: BTreeMap<String, u64>,
    last_age_out_timestamp: i64,
    last_age_out_tick: u64,
}

impl Default for ViewState {
    fn default() -> Self {
        Self {
            clock: ClockState::new(1),
            files: BTreeMap::new(),
            pending: Vec::new(),
            cursors: BTreeMap::new(),
            last_age_out_timestamp: 0,
            last_age_out_tick: 0,
        }
    }
}

#[derive(Debug)]
pub struct InMemoryView {
    name: String,
    root_path: PathBuf,
    case_sensitive: bool,
    ignore_rules: IgnoreRules,
    expensive_field_caches: Arc<RootScopedExpensiveFieldCaches>,
    ready: Mutex<bool>,
    ready_cv: Condvar,
    state: Mutex<ViewState>,
}

impl InMemoryView {
    pub fn new_pending(
        root_path: impl Into<PathBuf>,
        name: impl Into<String>,
        root_number: u64,
    ) -> Self {
        Self::new_pending_with_cache_limits(root_path, name, root_number, 256, 256)
    }

    pub fn new_pending_with_cache_limits(
        root_path: impl Into<PathBuf>,
        name: impl Into<String>,
        root_number: u64,
        sha1hex_max_items: usize,
        symlink_target_max_items: usize,
    ) -> Self {
        let mut state = ViewState {
            clock: ClockState::new(root_number),
            ..ViewState::default()
        };
        state.last_age_out_timestamp = now_unix_seconds();
        Self {
            name: name.into(),
            root_path: root_path.into(),
            case_sensitive: default_case_sensitivity(),
            ignore_rules: IgnoreRules::default(),
            expensive_field_caches: Arc::new(RootScopedExpensiveFieldCaches::new(
                sha1hex_max_items,
                symlink_target_max_items,
            )),
            ready: Mutex::new(false),
            ready_cv: Condvar::new(),
            state: Mutex::new(state),
        }
    }

    pub fn case_sensitive(&self) -> bool {
        self.case_sensitive
    }

    pub fn set_case_sensitive(&mut self, case_sensitive: bool) {
        self.case_sensitive = case_sensitive;
    }

    pub fn set_ignore_rules(&mut self, ignore_rules: IgnoreRules) {
        self.ignore_rules = ignore_rules;
    }

    pub fn expensive_field_caches(&self) -> Arc<RootScopedExpensiveFieldCaches> {
        Arc::clone(&self.expensive_field_caches)
    }

    pub fn mark_ready(&self) {
        let already_ready = {
            let ready = self.ready.lock().expect("ready lock poisoned");
            *ready
        };
        if already_ready {
            return;
        }

        self.crawl_root();

        let mut ready = self.ready.lock().expect("ready lock poisoned");
        if *ready {
            return;
        }
        *ready = true;
        self.ready_cv.notify_all();
    }

    pub fn advance_tick(&self) -> u64 {
        self.state
            .lock()
            .expect("state lock poisoned")
            .clock
            .advance_tick()
    }

    pub fn mark_recrawl(&self, reason: impl Into<String>) {
        self.mark_recrawl_with_warning(reason, None);
    }

    pub fn mark_recrawl_with_warning(&self, reason: impl Into<String>, warning: Option<String>) {
        let mut state = self.state.lock().expect("state lock poisoned");
        state.clock.mark_recrawl(reason, warning);
        let tick = state.clock.tick();
        let mut discovered = BTreeMap::new();
        crawl_directory(
            &self.root_path,
            &self.root_path,
            &self.ignore_rules,
            &mut discovered,
        );
        let observed_timestamp = now_unix_seconds();
        for record in state.files.values_mut() {
            if record.exists {
                record.exists = false;
                record.observed_tick = tick;
                record.observed_timestamp = observed_timestamp;
            }
        }
        for path in discovered.into_keys() {
            let timestamp = timestamp_for_path(&self.root_path.join(&path));
            let entry = state.files.entry(path.clone()).or_insert(FileRecord {
                path,
                exists: false,
                created_tick: tick,
                observed_tick: tick,
                created_timestamp: timestamp,
                observed_timestamp: timestamp,
            });
            if !entry.exists {
                entry.created_tick = tick;
                entry.created_timestamp = timestamp;
            }
            entry.exists = true;
            entry.observed_tick = tick;
            entry.observed_timestamp = timestamp;
        }
        state.files.retain(|_, entry| entry.exists);
        state.pending.clear();
    }

    pub fn set_named_cursor(&self, name: impl Into<String>, tick: u64) {
        self.state
            .lock()
            .expect("state lock poisoned")
            .cursors
            .insert(name.into(), tick);
    }

    pub fn named_cursor(&self, name: &str) -> Option<u64> {
        self.state
            .lock()
            .expect("state lock poisoned")
            .cursors
            .get(name)
            .copied()
    }

    pub fn named_cursors(&self) -> BTreeMap<String, u64> {
        self.state
            .lock()
            .expect("state lock poisoned")
            .cursors
            .clone()
    }

    pub fn consider_age_out(&self, gc_age_secs: i64, gc_interval_secs: i64) {
        if gc_interval_secs <= 0 {
            return;
        }
        let now = now_unix_seconds();
        let last = self
            .state
            .lock()
            .expect("state lock poisoned")
            .last_age_out_timestamp;
        if now <= last + gc_interval_secs {
            return;
        }
        self.perform_age_out(gc_age_secs);
    }

    pub fn perform_age_out(&self, gc_age_secs: i64) {
        let now = now_unix_seconds();
        let cutoff = now.saturating_sub(gc_age_secs.max(0));
        let mut state = self.state.lock().expect("state lock poisoned");
        state
            .files
            .retain(|_, record| record.exists || record.observed_timestamp > cutoff);
        state.last_age_out_timestamp = now;
        state.last_age_out_tick = state.clock.tick();
        let last_age_out_tick = state.last_age_out_tick;
        state.cursors.retain(|_, tick| *tick >= last_age_out_tick);
    }

    pub fn query_is_fresh_instance(&self, since: Option<&str>) -> bool {
        let state = self.state.lock().expect("state lock poisoned");
        resolve_since_boundary(&state.clock, state.last_age_out_tick, &state.cursors, since)
            .is_fresh_instance
    }

    pub fn query_snapshot(&self, since: Option<&str>) -> QuerySnapshot {
        let mut state = self.state.lock().expect("state lock poisoned");
        self.build_query_snapshot(&mut state, since)
    }

    pub fn query_snapshot_with_timeout(
        &self,
        since: Option<&str>,
        timeout: Duration,
    ) -> Result<QuerySnapshot, String> {
        let start = Instant::now();
        loop {
            match self.state.try_lock() {
                Ok(mut state) => return Ok(self.build_query_snapshot(&mut state, since)),
                Err(TryLockError::WouldBlock) => {
                    if start.elapsed() >= timeout {
                        return Err(format!(
                            "timed out waiting for view lock after {} ms",
                            timeout.as_millis()
                        ));
                    }
                    thread::sleep(Duration::from_millis(1));
                }
                Err(TryLockError::Poisoned(err)) => {
                    let mut state = err.into_inner();
                    return Ok(self.build_query_snapshot(&mut state, since));
                }
            }
        }
    }

    #[doc(hidden)]
    pub fn hold_query_lock_for_test(
        &self,
        ready: std::sync::mpsc::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
    ) {
        let _state = self.state.lock().expect("state lock poisoned");
        let _ = ready.send(());
        let _ = release.recv();
    }

    pub fn sync_clock_string(&self) -> String {
        let mut state = self.state.lock().expect("state lock poisoned");
        let tick = state.clock.advance_tick();
        state.clock.render_tick_clock(tick)
    }

    pub fn apply_watcher_outcome(&self, outcome: &WatcherOutcome) {
        match outcome {
            WatcherOutcome::ApplyEvents(changes) => {
                if !changes.is_empty() {
                    self.apply_changes(changes);
                }
            }
            WatcherOutcome::DesyncedRecrawl { reason } => {
                self.mark_recrawl(reason.clone());
            }
            WatcherOutcome::CancelRoot => {}
        }
    }

    pub fn snapshot_files(&self) -> Vec<FileRecord> {
        self.state
            .lock()
            .expect("state lock poisoned")
            .files
            .values()
            .cloned()
            .collect()
    }

    fn build_query_snapshot(&self, state: &mut ViewState, since: Option<&str>) -> QuerySnapshot {
        let clock = state.clock.clone();
        let last_age_out_tick = state.last_age_out_tick;
        let since_boundary =
            resolve_since_boundary_mut(&clock, last_age_out_tick, &mut state.cursors, since);
        QuerySnapshot {
            root_path: self.root_path.clone(),
            current_clock: state.clock.current_clock_string(),
            clock_prefix: state.clock.clock_prefix(),
            is_fresh_instance: since_boundary.is_fresh_instance,
            since_tick: since_boundary.tick,
            files: state.files.values().cloned().collect(),
            expensive_field_caches: Arc::clone(&self.expensive_field_caches),
        }
    }

    pub fn pending_changes(&self) -> Vec<FileChange> {
        self.state
            .lock()
            .expect("state lock poisoned")
            .pending
            .clone()
    }

    pub fn clear_watcher_debug_info(&self) {
        self.state
            .lock()
            .expect("state lock poisoned")
            .pending
            .clear();
    }

    pub fn reconcile_with_disk(&self) {
        let mut discovered = BTreeMap::new();
        crawl_directory(
            &self.root_path,
            &self.root_path,
            &self.ignore_rules,
            &mut discovered,
        );

        let mut state = self.state.lock().expect("state lock poisoned");
        let tick = state.clock.advance_tick();
        let observed_timestamp = now_unix_seconds();
        let mut changes = Vec::new();

        for path in discovered.into_keys() {
            let absolute_path = self.root_path.join(&path);
            let timestamp = timestamp_for_path(&absolute_path);
            let entry = state.files.entry(path.clone()).or_insert(FileRecord {
                path: path.clone(),
                exists: false,
                created_tick: tick,
                observed_tick: tick,
                created_timestamp: timestamp,
                observed_timestamp: timestamp,
            });

            if !entry.exists {
                entry.created_tick = tick;
                entry.created_timestamp = timestamp;
                changes.push(FileChange {
                    path: absolute_path,
                    kind: FileChangeKind::Create,
                });
                entry.observed_tick = tick;
                entry.observed_timestamp = timestamp;
            } else if entry.observed_timestamp != timestamp {
                changes.push(FileChange {
                    path: absolute_path,
                    kind: FileChangeKind::Modify,
                });
                entry.observed_tick = tick;
                entry.observed_timestamp = timestamp;
            }
            entry.exists = true;
        }

        let existing_paths = state
            .files
            .iter()
            .filter_map(|(path, record)| record.exists.then_some(path.clone()))
            .collect::<Vec<_>>();
        for path in existing_paths {
            if self.root_path.join(&path).symlink_metadata().is_err() {
                if let Some(record) = state.files.get_mut(&path) {
                    record.exists = false;
                    record.observed_tick = tick;
                    record.observed_timestamp = observed_timestamp;
                }
                changes.push(FileChange {
                    path: self.root_path.join(path),
                    kind: FileChangeKind::Delete,
                });
            }
        }

        state.pending.extend(changes);
    }

    pub fn drain_pending_changes(&self) -> Vec<FileChange> {
        let mut state = self.state.lock().expect("state lock poisoned");
        std::mem::take(&mut state.pending)
    }

    pub fn is_settled(&self) -> bool {
        self.state
            .lock()
            .expect("state lock poisoned")
            .pending
            .is_empty()
    }

    fn crawl_root(&self) {
        let mut discovered = BTreeMap::new();
        crawl_directory(
            &self.root_path,
            &self.root_path,
            &self.ignore_rules,
            &mut discovered,
        );

        let mut state = self.state.lock().expect("state lock poisoned");
        for path in discovered.into_keys() {
            let absolute_path = self.root_path.join(&path);
            state.files.entry(path.clone()).or_insert(FileRecord {
                path,
                exists: true,
                created_tick: 0,
                observed_tick: 0,
                created_timestamp: timestamp_for_path(&absolute_path),
                observed_timestamp: timestamp_for_path(&absolute_path),
            });
        }
    }

    fn apply_changes(&self, changes: &[FileChange]) {
        self.apply_changes_with_cookie_sync(changes, None);
    }

    pub fn apply_changes_with_cookie_sync(
        &self,
        changes: &[FileChange],
        cookie_sync: Option<&CookieSync>,
    ) {
        let mut state = self.state.lock().expect("state lock poisoned");
        let tick = state.clock.advance_tick();
        let mut observed_cookies = Vec::new();
        for change in changes {
            if cookie_sync.is_some_and(|sync| sync.is_cookie_path(&change.path)) {
                observed_cookies.push(change.path.clone());
                continue;
            }

            let Some(mut path) = relative_change_path(&self.root_path, &change.path) else {
                continue;
            };
            if self.ignore_rules.ignores_path(&path) {
                continue;
            }

            let observed_timestamp = now_unix_seconds();
            if !self.case_sensitive {
                if let Some(existing_path) = find_case_insensitive_existing(&state.files, &path) {
                    match change.kind {
                        FileChangeKind::Delete => {
                            path = existing_path;
                        }
                        FileChangeKind::Create | FileChangeKind::Modify
                            if existing_path != path =>
                        {
                            if let Some(existing) = state.files.get_mut(&existing_path) {
                                existing.exists = false;
                                existing.observed_tick = tick;
                                existing.observed_timestamp = observed_timestamp;
                            }
                            mark_descendants_deleted(
                                &mut state.files,
                                &existing_path,
                                tick,
                                observed_timestamp,
                            );
                        }
                        FileChangeKind::Create | FileChangeKind::Modify => {}
                    }
                }
            }

            let should_materialize_descendants = {
                let entry = state.files.entry(path.clone()).or_insert(FileRecord {
                    path: path.clone(),
                    exists: false,
                    created_tick: tick,
                    observed_tick: tick,
                    created_timestamp: observed_timestamp,
                    observed_timestamp,
                });

                entry.observed_tick = tick;
                entry.observed_timestamp = observed_timestamp;
                match change.kind {
                    FileChangeKind::Create | FileChangeKind::Modify => {
                        if !entry.exists {
                            entry.created_tick = tick;
                            entry.created_timestamp = entry.observed_timestamp;
                        }
                        entry.exists = true;
                        true
                    }
                    FileChangeKind::Delete => {
                        entry.exists = false;
                        mark_descendants_deleted(&mut state.files, &path, tick, observed_timestamp);
                        false
                    }
                }
            };
            if should_materialize_descendants {
                materialize_directory_descendants(
                    &mut state.files,
                    &self.root_path,
                    &path,
                    &self.ignore_rules,
                    tick,
                    observed_timestamp,
                );
            }
            if matches!(change.kind, FileChangeKind::Create | FileChangeKind::Delete) {
                touch_parent_directory(&mut state.files, &self.root_path, &path, tick);
            }
            state.pending.push(change.clone());
        }
        drop(state);

        if let Some(sync) = cookie_sync {
            for cookie in observed_cookies {
                sync.notify_cookie(&cookie);
            }
        }
    }
}

fn find_case_insensitive_existing(
    files: &BTreeMap<PathBuf, FileRecord>,
    path: &Path,
) -> Option<PathBuf> {
    files
        .iter()
        .find(|(candidate, record)| record.exists && path_eq_ignore_ascii_case(candidate, path))
        .map(|(candidate, _)| candidate.clone())
}

fn path_eq_ignore_ascii_case(left: &Path, right: &Path) -> bool {
    left.to_string_lossy()
        .eq_ignore_ascii_case(&right.to_string_lossy())
}

fn touch_parent_directory(
    files: &mut BTreeMap<PathBuf, FileRecord>,
    root_path: &Path,
    path: &Path,
    tick: u64,
) {
    let Some(parent) = path.parent() else {
        return;
    };
    if parent.as_os_str().is_empty() {
        return;
    }

    let observed_timestamp = timestamp_for_path(&root_path.join(parent));
    let entry = files.entry(parent.to_path_buf()).or_insert(FileRecord {
        path: parent.to_path_buf(),
        exists: true,
        created_tick: tick,
        observed_tick: tick,
        created_timestamp: observed_timestamp,
        observed_timestamp,
    });
    entry.exists = true;
    entry.observed_tick = tick;
    entry.observed_timestamp = observed_timestamp;
}

fn materialize_directory_descendants(
    files: &mut BTreeMap<PathBuf, FileRecord>,
    root_path: &Path,
    path: &Path,
    ignore_rules: &IgnoreRules,
    tick: u64,
    observed_timestamp: i64,
) {
    let absolute = root_path.join(path);
    let Ok(metadata) = std::fs::symlink_metadata(&absolute) else {
        return;
    };
    if !metadata.is_dir() {
        return;
    }

    let mut discovered = BTreeMap::new();
    crawl_directory(root_path, &absolute, ignore_rules, &mut discovered);
    for descendant in discovered.into_keys() {
        let entry = files.entry(descendant.clone()).or_insert(FileRecord {
            path: descendant,
            exists: false,
            created_tick: tick,
            observed_tick: tick,
            created_timestamp: observed_timestamp,
            observed_timestamp,
        });
        if !entry.exists {
            entry.created_tick = tick;
            entry.created_timestamp = observed_timestamp;
            entry.observed_tick = tick;
            entry.observed_timestamp = observed_timestamp;
        }
        entry.exists = true;
    }
}

fn mark_descendants_deleted(
    files: &mut BTreeMap<PathBuf, FileRecord>,
    path: &Path,
    tick: u64,
    observed_timestamp: i64,
) {
    for (descendant, record) in files.iter_mut() {
        if descendant != path && descendant.starts_with(path) {
            record.exists = false;
            record.observed_tick = tick;
            record.observed_timestamp = observed_timestamp;
        }
    }
}

impl QueryableView for InMemoryView {
    fn name(&self) -> &str {
        &self.name
    }

    fn wait_until_ready(&self) {
        let mut ready = self.ready.lock().expect("ready lock poisoned");
        while !*ready {
            ready = self.ready_cv.wait(ready).expect("ready wait poisoned");
        }
    }

    fn current_clock_string(&self) -> String {
        self.state
            .lock()
            .expect("state lock poisoned")
            .clock
            .current_clock_string()
    }

    fn current_tick(&self) -> u64 {
        self.state.lock().expect("state lock poisoned").clock.tick()
    }

    fn is_fresh_instance(&self) -> bool {
        self.state
            .lock()
            .expect("state lock poisoned")
            .clock
            .is_fresh_instance()
    }

    fn recrawl_info(&self) -> Option<RecrawlInfo> {
        self.state
            .lock()
            .expect("state lock poisoned")
            .clock
            .recrawl_info()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SinceBoundary {
    tick: Option<u64>,
    is_fresh_instance: bool,
}

fn resolve_since_boundary(
    clock: &ClockState,
    last_age_out_tick: u64,
    cursors: &BTreeMap<String, u64>,
    since: Option<&str>,
) -> SinceBoundary {
    let named_cursor_tick = since.and_then(parse_clock).and_then(|parsed| match parsed {
        ParsedClock::NamedCursor(name) => cursors.get(&format!("n:{name}")).copied(),
        _ => None,
    });
    let (tick, is_fresh_instance) =
        clock.resolve_since_boundary(since, last_age_out_tick, named_cursor_tick);
    SinceBoundary {
        tick,
        is_fresh_instance,
    }
}

fn resolve_since_boundary_mut(
    clock: &ClockState,
    last_age_out_tick: u64,
    cursors: &mut BTreeMap<String, u64>,
    since: Option<&str>,
) -> SinceBoundary {
    let Some(since) = since else {
        return SinceBoundary {
            tick: None,
            is_fresh_instance: true,
        };
    };

    if let Some(ParsedClock::NamedCursor(name)) = parse_clock(since) {
        let previous = cursors.insert(format!("n:{name}"), clock.tick());
        let (tick, is_fresh_instance) =
            clock.resolve_since_boundary(Some(since), last_age_out_tick, previous);
        return SinceBoundary {
            tick,
            is_fresh_instance,
        };
    }

    resolve_since_boundary(clock, last_age_out_tick, cursors, Some(since))
}

fn crawl_directory(
    root: &Path,
    path: &Path,
    ignore_rules: &IgnoreRules,
    files: &mut BTreeMap<PathBuf, ()>,
) {
    let Ok(entries) = std::fs::read_dir(path) else {
        return;
    };

    for entry in entries.flatten() {
        let child = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };

        if file_type.is_dir() {
            if let Some(relative) = relative_change_path(root, &child) {
                if ignore_rules.includes_directory_entry(&relative) {
                    files.insert(relative.clone(), ());
                }
                if ignore_rules.should_recurse_into_dir(&relative) {
                    crawl_directory(root, &child, ignore_rules, files);
                }
                continue;
            }
            continue;
        }

        let Some(relative) = relative_change_path(root, &child) else {
            continue;
        };
        if ignore_rules.ignores_path(&relative) {
            continue;
        }
        files.insert(relative, ());
    }
}

fn now_unix_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn timestamp_for_path(path: &Path) -> i64 {
    std::fs::symlink_metadata(path)
        .ok()
        .and_then(|metadata| metadata.modified().ok())
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_else(now_unix_seconds)
}

fn default_case_sensitivity() -> bool {
    !cfg!(target_os = "macos")
}

fn relative_change_path(root: &Path, path: &Path) -> Option<PathBuf> {
    let relative = path
        .strip_prefix(root)
        .map(Path::to_path_buf)
        .ok()
        .or_else(|| macos_alias_relative_path(root, path))?;
    if relative.as_os_str().is_empty() {
        return None;
    }
    if relative
        .components()
        .any(|component| matches!(component, Component::ParentDir | Component::RootDir))
    {
        return None;
    }
    Some(relative.components().collect())
}

#[cfg(target_os = "macos")]
fn macos_alias_relative_path(root: &Path, path: &Path) -> Option<PathBuf> {
    let root = rewrite_private_var_alias(root);
    let path = rewrite_private_var_alias(path);
    path.strip_prefix(root).ok().map(Path::to_path_buf)
}

#[cfg(not(target_os = "macos"))]
fn macos_alias_relative_path(_root: &Path, _path: &Path) -> Option<PathBuf> {
    None
}

#[cfg(target_os = "macos")]
fn rewrite_private_var_alias(path: &Path) -> PathBuf {
    let original_text = path.to_string_lossy();
    if original_text.starts_with("/var/") {
        return PathBuf::from(original_text.replacen("/var/", "/private/var/", 1));
    }
    path.to_path_buf()
}

fn component_count(path: &Path) -> usize {
    path.components()
        .filter(|component| matches!(component, Component::Normal(_)))
        .count()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::cookie_sync::{CookieSync, SyncWaitOutcome};
    use crate::watcher::FileChangeKind;

    fn unique_temp_root(label: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "watchman-view-cookie-sync-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    #[test]
    fn cookie_sync_filters_cookie_paths_from_view_state() {
        let root = unique_temp_root("filters");
        let view = InMemoryView::new_pending(&root, "inotify", 1);
        let sync = CookieSync::new(&root);
        let pending = sync.sync().unwrap();
        let cookie = pending.cookie_file_names()[0].clone();

        view.apply_changes_with_cookie_sync(
            &[
                FileChange {
                    path: root.join("visible.txt"),
                    kind: FileChangeKind::Create,
                },
                FileChange {
                    path: cookie.clone(),
                    kind: FileChangeKind::Create,
                },
            ],
            Some(&sync),
        );

        let paths: Vec<PathBuf> = view
            .snapshot_files()
            .into_iter()
            .map(|entry| entry.path)
            .collect();
        assert!(paths.contains(&PathBuf::from("visible.txt")));
        assert!(!paths.iter().any(|path| path == &cookie));

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn cookie_sync_notifies_only_after_batch_is_applied() {
        let root = unique_temp_root("ordering");
        let view = InMemoryView::new_pending(&root, "inotify", 1);
        let sync = CookieSync::new(&root);
        let pending = sync.sync().unwrap();
        let cookie = pending.cookie_file_names()[0].clone();

        view.apply_changes_with_cookie_sync(
            &[
                FileChange {
                    path: root.join("before-cookie.txt"),
                    kind: FileChangeKind::Create,
                },
                FileChange {
                    path: cookie,
                    kind: FileChangeKind::Create,
                },
            ],
            Some(&sync),
        );

        let waited = pending.wait(Duration::from_millis(250)).unwrap();
        match waited {
            SyncWaitOutcome::Observed(result) => {
                assert_eq!(result.cookie_file_names.len(), 1);
                let paths: Vec<PathBuf> = view
                    .snapshot_files()
                    .into_iter()
                    .map(|entry| entry.path)
                    .collect();
                assert!(paths.contains(&PathBuf::from("before-cookie.txt")));
            }
            SyncWaitOutcome::Aborted => panic!("cookie sync should have been observed"),
        }

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn cookie_sync_abort_releases_waiters_for_retry() {
        let root = unique_temp_root("abort");
        let sync = CookieSync::new(&root);
        let pending = sync.sync().unwrap();

        sync.abort_all_cookies();
        let outcome = pending.wait(Duration::from_millis(250)).unwrap();
        assert_eq!(outcome, SyncWaitOutcome::Aborted);

        let _ = std::fs::remove_dir_all(root);
    }
}
</file>

<file path="README.md">
# watchman-rs

[![License](https://img.shields.io/github/license/auron-labs/watchman-rs?style=flat-square)](LICENSE)
[![CI](https://img.shields.io/github/actions/workflow/status/auron-labs/watchman-rs/rust.yml?branch=main&style=flat-square&label=ci)](https://github.com/auron-labs/watchman-rs/actions/workflows/rust.yml)
[![Release](https://img.shields.io/github/v/release/auron-labs/watchman-rs?sort=semver&style=flat-square)](https://github.com/auron-labs/watchman-rs/releases)

`watchman-rs` is a Rust workspace for running a Watchman-compatible daemon, using a Rust client API, and working with BSER payloads.

If you are here to try the daemon locally, start with the quick start below. If you want crate-level details or deeper behavior, the `docs/` folder has the full reference set.

## What this repository is for

This repo is useful if you want to:

- run a Rust-native Watchman-compatible daemon,
- inspect a Watchman instance with `watchman audit` and `watchman diag`,
- embed Watchman client support in a Rust application, or
- read and write BSER data in Rust.

The workspace has three crates:

- `crates/watchman`: the `watchman` daemon binary and diagnostics CLI
- `crates/watchman-client`: the standalone `watchman_client` Rust client API
- `crates/unison-fsmonitor`: the `unison-fsmonitor` V1 helper for Unison
- `crates/serde_bser`: serde support for Watchman's BSER encoding

## Rust client API highlights

- `watchman_client::prelude::*` exposes the query-expression builders and typed query-result fields.
- `watchman` temporarily re-exports the same client API for existing callers; new code should depend on `watchman-client`.
- Query expressions include both the existing case-sensitive terms and the case-insensitive wrappers: `Expr::DirName`/`Expr::IDirName`, `Expr::Match`/`Expr::IMatch`, `Expr::Name`/`Expr::IName`, and `Expr::Pcre`/`Expr::IPcre`.
- Query result fields are exposed as typed wrappers for `query_result_type!`, including integer timestamp fields such as `ATimeField`, `ATimeInMillisecondsField`, `ATimeInMicrosecondsField`, `ATimeInNanosecondsField`, `MTimeInMillisecondsField`, `MTimeInMicrosecondsField`, `MTimeInNanosecondsField`, `CTimeInMillisecondsField`, `CTimeInMicrosecondsField`, and `CTimeInNanosecondsField`.
- You do not need to manually deserialize raw Watchman field names like `atime_ms` or `mtime_ns`; the provided field wrappers handle the serde mapping.

## Quick start

### 1. Build or install `watchman`

If you want a released binary, the release workflow publishes archives and a Homebrew formula through `aaronflorey/homebrew-tap`.

If you want to build from this checkout, the repo is pinned to stable Rust with `mise.toml`:

```sh
mise exec -- cargo build --workspace
```

Without `mise`:

```sh
cargo build --workspace
```

If you want the binary on your `PATH` from this checkout:

```sh
cargo install --path crates/watchman
cargo install --path crates/unison-fsmonitor
```

### 2. Start the daemon

`watchman` daemonizes by default on Unix. Without `--unix-listener-path`, it binds the default per-user runtime socket (`$XDG_RUNTIME_DIR/watchman-<euid>.sock`):

### Use with Unison

Install `unison-fsmonitor` on every machine hosting a local Unison replica,
then place it beside `unison` or on `PATH`. It speaks only the V1 helper
protocol on stdout; diagnostics are sent to stderr.

By default the helper tries Watchman when its first watch is requested, then
uses native recursive notifications if Watchman is unavailable. Set
`UNISON_FSMONITOR_BACKEND=watchman` or `notify` to require one backend, and
set `UNISON_FSMONITOR_WATCHMAN=/path/to/watchman` to select a daemon CLI. The
Watchman discovery order is `WATCHMAN_SOCK`, this explicit executable, a
sibling `watchman` binary, then `PATH`.

For a bounded local smoke check, run Unison with `-repeat watch`, edit a file,
and confirm one synchronization occurs without restarting Unison. Linux and
macOS archives include both binaries. Windows is built and tested as a
workspace platform, but no Windows release artifact is published yet.

```sh
watchman --foreground
```

To use an explicit socket path with a pidfile and logfile:

```sh
watchman \
  --unix-listener-path=/tmp/watchman-rs.sock \
  --pidfile=/tmp/watchman-rs.pid \
  --logfile=/tmp/watchman-rs.log
```

On Unix, runtime directories and sockets are owner-only for the supported
single-user daemon mode. Group-sharing settings (`sock_access.group`,
`sock_access.others`, `sock_group`, and `secondary_sock_group`) are unsupported
and cause startup to fail.

Useful optional paths:

- `--logfile=/path/to/watchman.log`
- `--statefile=/path/to/state.json`
- `--pidfile=/path/to/watchman.pid`

`--statefile` is optional disposable, best-effort convenience state. Unreadable,
corrupt, or unsupported files are skipped with a warning and do not block
daemon startup; the operator may safely remove the file. Crash durability,
backups, and transactional mutation rollback are not provided.

### 3. Talk to that daemon

If you started the daemon with the default socket, client commands discover it automatically:

```sh
watchman audit /path/to/repo
```

If you used an explicit `--unix-listener-path`, point client commands at that socket:

```sh
WATCHMAN_SOCK=/tmp/watchman-rs.sock watchman audit /path/to/repo
```

`watchman audit` compares the filesystem against Watchman's view of a repository root.

To collect shareable diagnostics instead:

```sh
watchman diag
```

`watchman diag` reports daemon and client health and failure summaries without
printing raw configuration, environment values, command output, state or log
contents, or full local paths.

## A few things worth knowing up front

- On Unix, omitting `--foreground` causes a double-fork daemon launch. Use `--foreground` when you want logs and startup errors in the current terminal.
- Daemon mode and subcommand mode are separate. Do not combine daemon flags such as `--foreground` or `--unix-listener-path` with `audit` or `diag`.
- The daemon and client use Unix domain sockets on Unix and named pipes on Windows. `--named-pipe-path` is accepted on Unix for CLI compatibility and ignored there.
- `watchman_client::Connector::new()` initializes its endpoint from `WATCHMAN_SOCK` when set, and otherwise falls back to `watchman --output-encoding bser-v2 get-sockname`. Calling `unix_domain_socket` or `watchman_cli_path` on the builder overrides the corresponding default. The daemon's `audit` and `diag` subcommands expose these as `--socket` and `--watchman-cli-path`.
- Root detection defaults to `.watchmanconfig`, `.hg`, `.git`, and `.svn`.

## Troubleshooting

- If the daemon appears to start and then disappear, pass `--foreground` once to surface startup errors in the current terminal.
- If binding the socket fails, make sure the parent directory already exists and is writable. When omitting `--unix-listener-path`, ensure `XDG_RUNTIME_DIR` points to a writable directory.
- If `audit` or `diag` talks to the wrong server, pass `--socket=/path/to/socket` or set `WATCHMAN_SOCK` explicitly. Use `--watchman-cli-path=/path/to/watchman` if fallback discovery should use a non-default CLI.
- If root resolution fails in tests or local experiments, create a `.watchmanconfig` file in the repository root you want to watch, or run `watch-project` from a directory containing one of the configured root markers.

More detailed failure modes live in [`docs/troubleshooting.md`](docs/troubleshooting.md).

## Development

Local setup and release notes live in [`docs/development.md`](docs/development.md).

The CI-backed workspace commands are:

```sh
mise exec -- cargo build --workspace
mise exec -- cargo test --workspace
mise exec -- cargo fmt --check
mise exec -- cargo clippy --workspace --all-targets -- -D warnings
```

Without `mise`, run the same `cargo` commands directly.

For upstream Watchman parity, there is also a dedicated smoke test:

```sh
WATCHMAN_CPP_BIN="$(command -v watchman)" \
  mise exec -- cargo test -p watchman --test cpp_smoketest -- --ignored
```

## Documentation

Start here if you want more detail:

- [`docs/getting-started.md`](docs/getting-started.md)
- [`docs/configuration.md`](docs/configuration.md)
- [`docs/cli.md`](docs/cli.md)
- [`docs/api.md`](docs/api.md)
- [`docs/troubleshooting.md`](docs/troubleshooting.md)
</file>

<file path="crates/watchman/src/root.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::config::{Configuration, default_global_config_path};
use crate::cookie_sync::{CookieSync, SyncResult};
use crate::fs_detect::{detect_case_sensitivity, detect_filesystem_type};
use crate::view::{ExpensiveFieldCacheStats, IgnoreRules, InMemoryView, QueryableView};
use crate::watcher::{
    WatcherBackendRuntime, WatcherNameStatus, WatcherOutcome, attach_watcher_backend,
    classify_watcher_name,
};

const WATCHER_CONFIG_KEY: &str = "watcher";
const DEFAULT_CONTENT_HASH_MAX_ITEMS: usize = 128 * 1024;
const DEFAULT_CONTENT_HASH_NEGATIVE_CACHE_TTL_MS: u64 = 2_000;
const DEFAULT_CONTENT_HASH_MAX_WARM_PER_SETTLE: usize = 1_024;
const DEFAULT_SYMLINK_TARGET_MAX_ITEMS: usize = 32 * 1024;

fn default_watcher() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "fsevents"
    }

    #[cfg(not(target_os = "macos"))]
    {
        "inotify"
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RootCacheConfig {
    pub content_hash_max_items: usize,
    pub content_hash_negative_cache_ttl: Duration,
    pub content_hash_warming: bool,
    pub content_hash_max_warm_per_settle: usize,
    pub content_hash_warm_wait_before_settle: bool,
    pub symlink_target_max_items: usize,
}

impl Default for RootCacheConfig {
    fn default() -> Self {
        Self {
            content_hash_max_items: DEFAULT_CONTENT_HASH_MAX_ITEMS,
            content_hash_negative_cache_ttl: Duration::from_millis(
                DEFAULT_CONTENT_HASH_NEGATIVE_CACHE_TTL_MS,
            ),
            content_hash_warming: false,
            content_hash_max_warm_per_settle: DEFAULT_CONTENT_HASH_MAX_WARM_PER_SETTLE,
            content_hash_warm_wait_before_settle: false,
            symlink_target_max_items: DEFAULT_SYMLINK_TARGET_MAX_ITEMS,
        }
    }
}

impl RootCacheConfig {
    fn from_config(config: &Configuration) -> io::Result<Self> {
        Ok(Self {
            content_hash_max_items: usize_from_nonnegative_u64(
                "content_hash_max_items",
                get_nonnegative_u64(
                    config,
                    "content_hash_max_items",
                    "content_hash_max_items",
                    DEFAULT_CONTENT_HASH_MAX_ITEMS as u64,
                )?,
            )?,
            content_hash_negative_cache_ttl: Duration::from_millis(get_nonnegative_u64(
                config,
                "content_hash_negative_cache_ttl_ms",
                "content_hash_negative_cache_ttl_ms",
                DEFAULT_CONTENT_HASH_NEGATIVE_CACHE_TTL_MS,
            )?),
            content_hash_warming: config.get_bool("content_hash_warming", false)?,
            content_hash_max_warm_per_settle: usize_from_nonnegative_u64(
                "content_hash_max_warm_per_settle",
                get_nonnegative_u64(
                    config,
                    "content_hash_max_warm_per_settle",
                    "content_hash_max_warm_per_settle",
                    DEFAULT_CONTENT_HASH_MAX_WARM_PER_SETTLE as u64,
                )?,
            )?,
            content_hash_warm_wait_before_settle: config
                .get_bool("content_hash_warm_wait_before_settle", false)?,
            symlink_target_max_items: usize_from_nonnegative_u64(
                "symlink_target_max_items",
                get_nonnegative_u64(
                    config,
                    "symlink_target_max_items",
                    "symlink_target_max_items",
                    DEFAULT_SYMLINK_TARGET_MAX_ITEMS as u64,
                )?,
            )?,
        })
    }
}

fn validate_watcher_name(watcher: &str) -> io::Result<()> {
    if watcher == "auto" {
        return Ok(());
    }

    match classify_watcher_name(watcher) {
        WatcherNameStatus::Supported => Ok(()),
        WatcherNameStatus::PlatformIncompatible => Err(io::Error::new(
            ErrorKind::Unsupported,
            format!(
                "{WATCHER_CONFIG_KEY} refers to unsupported watcher backend `{watcher}` on this platform"
            ),
        )),
        WatcherNameStatus::KnownButUnimplemented => Err(io::Error::new(
            ErrorKind::Unsupported,
            format!("{WATCHER_CONFIG_KEY} refers to unsupported watcher backend `{watcher}`"),
        )),
        WatcherNameStatus::Unknown => Err(io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "{WATCHER_CONFIG_KEY} must be one of `auto`, `inotify`, `fsevents`, `eden`, `kqueue`, or `win32`; got `{watcher}`"
            ),
        )),
    }
}

fn resolve_configured_watcher(config: &Configuration, watcher: &str) -> io::Result<String> {
    validate_watcher_name(watcher)?;

    let resolved = if watcher == "auto" {
        config.get_string(WATCHER_CONFIG_KEY, watcher)?
    } else {
        watcher.to_string()
    };

    validate_watcher_name(&resolved)?;
    if resolved == "auto" {
        Ok(default_watcher().to_string())
    } else {
        Ok(resolved)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RootIdentity {
    dev: u64,
    ino: u64,
}

impl RootIdentity {
    fn for_path(path: &Path) -> Option<Self> {
        let metadata = path.metadata().ok()?;
        Some(Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
        })
    }
}

#[derive(Debug)]
pub struct WatchedRoot {
    canonical_path: PathBuf,
    watcher: String,
    config: Configuration,
    cache_config: RootCacheConfig,
    root_identity: Option<RootIdentity>,
    view: Arc<InMemoryView>,
    cookie_sync: CookieSync,
    backend: Mutex<Option<WatcherBackendRuntime>>,
    canceled: Mutex<bool>,
    asserted_states: Mutex<BTreeSet<String>>,
    created_at: Instant,
    last_activity: Mutex<Instant>,
    warning: Mutex<Option<String>>,
    failure_reason: Mutex<Option<String>>,
    recrawl_count: Mutex<u64>,
    last_reap_timestamp: Mutex<Instant>,
    enable_parallel_crawl: Mutex<bool>,
}

impl WatchedRoot {
    pub fn new(
        canonical_path: PathBuf,
        watcher: impl Into<String>,
        root_number: u64,
        config: Configuration,
        cache_config: RootCacheConfig,
        case_sensitive: bool,
    ) -> Self {
        let watcher = watcher.into();
        let root_identity = RootIdentity::for_path(&canonical_path);
        let mut view = InMemoryView::new_pending_with_cache_limits(
            canonical_path.clone(),
            watcher.clone(),
            root_number,
            cache_config.content_hash_max_items,
            cache_config.symlink_target_max_items,
        );
        view.set_case_sensitive(case_sensitive);
        if let Ok(ignore_rules) = ignore_rules_for_config(&config) {
            view.set_ignore_rules(ignore_rules);
        }
        Self {
            canonical_path: canonical_path.clone(),
            config,
            cache_config,
            root_identity,
            view: Arc::new(view),
            cookie_sync: CookieSync::new(canonical_path.clone()),
            watcher,
            backend: Mutex::new(None),
            canceled: Mutex::new(false),
            asserted_states: Mutex::new(BTreeSet::new()),
            created_at: Instant::now(),
            last_activity: Mutex::new(Instant::now()),
            warning: Mutex::new(None),
            failure_reason: Mutex::new(None),
            recrawl_count: Mutex::new(0),
            last_reap_timestamp: Mutex::new(Instant::now()),
            enable_parallel_crawl: Mutex::new(true),
        }
    }

    pub fn canonical_path(&self) -> &Path {
        &self.canonical_path
    }

    pub fn watcher(&self) -> &str {
        &self.watcher
    }

    pub fn wait_until_ready(&self) {
        self.view.wait_until_ready();
    }

    pub fn mark_ready(&self) {
        self.view.mark_ready();
    }

    pub fn has_backend(&self) -> bool {
        self.backend
            .lock()
            .expect("backend lock poisoned")
            .is_some()
    }

    pub fn backend_name(&self) -> Option<String> {
        self.backend
            .lock()
            .expect("backend lock poisoned")
            .as_ref()
            .map(|backend| backend.watcher_name().to_string())
    }

    pub fn prepare_for_use(&self) -> io::Result<()> {
        if !self.has_backend() {
            let backend = attach_watcher_backend(self.watcher(), self.canonical_path())?;
            let mut slot = self.backend.lock().expect("backend lock poisoned");
            if slot.is_none() {
                *slot = Some(backend);
                self.mark_ready();
                self.set_permission_warning_from_tree();
            }
        }
        self.wait_until_ready();
        Ok(())
    }

    pub fn current_clock_string(&self) -> String {
        self.view.current_clock_string()
    }

    pub fn is_fresh_instance(&self) -> bool {
        self.view.is_fresh_instance()
    }

    pub fn view(&self) -> Arc<InMemoryView> {
        Arc::clone(&self.view)
    }

    pub fn cache_config(&self) -> &RootCacheConfig {
        &self.cache_config
    }

    pub fn expensive_field_caches(&self) -> Arc<crate::view::RootScopedExpensiveFieldCaches> {
        self.view.expensive_field_caches()
    }

    pub fn content_hash_cache_stats(&self) -> ExpensiveFieldCacheStats {
        self.expensive_field_caches().sha1hex_stats()
    }

    pub fn symlink_target_cache_stats(&self) -> ExpensiveFieldCacheStats {
        self.expensive_field_caches().symlink_target_stats()
    }

    pub fn apply_watcher_outcome(&self, outcome: WatcherOutcome) {
        let mut should_touch_activity = false;
        match &outcome {
            WatcherOutcome::ApplyEvents(changes) => {
                if !changes.is_empty() {
                    self.view
                        .apply_changes_with_cookie_sync(changes, Some(&self.cookie_sync));
                    should_touch_activity = true;
                }
            }
            WatcherOutcome::DesyncedRecrawl { reason } => {
                let warning = self.schedule_recrawl_warning(reason);
                self.view.mark_recrawl_with_warning(reason.clone(), warning);
                self.cookie_sync.abort_all_cookies();
                should_touch_activity = true;
            }
            WatcherOutcome::CancelRoot => {}
        }
        if should_touch_activity {
            let mut last = self.last_activity.lock().expect("activity lock poisoned");
            *last = Instant::now();
        }
        if matches!(outcome, WatcherOutcome::CancelRoot) {
            self.cancel();
        }
    }

    pub fn mark_debug_recrawl(&self) {
        let warning = self.schedule_recrawl_warning("debug-recrawl");
        self.view
            .mark_recrawl_with_warning("debug-recrawl", warning);
        self.cookie_sync.abort_all_cookies();
        let mut last = self.last_activity.lock().expect("activity lock poisoned");
        *last = Instant::now();
    }

    pub fn set_asserted_state(&self, name: &str, enter: bool) {
        let mut asserted = self
            .asserted_states
            .lock()
            .expect("asserted states lock poisoned");
        if enter {
            asserted.insert(name.to_string());
        } else {
            asserted.remove(name);
        }
    }

    pub fn asserted_states(&self) -> BTreeSet<String> {
        self.asserted_states
            .lock()
            .expect("asserted states lock poisoned")
            .clone()
    }

    pub fn uptime_seconds(&self) -> u64 {
        self.created_at.elapsed().as_secs()
    }

    pub fn filesystem_type(&self) -> String {
        detect_filesystem_type(&self.canonical_path).unwrap_or_else(|_| "unknown".to_string())
    }

    pub fn set_parallel_crawl(&self, enabled: bool) {
        *self
            .enable_parallel_crawl
            .lock()
            .expect("parallel crawl lock poisoned") = enabled;
    }

    pub fn parallel_crawl_enabled(&self) -> bool {
        *self
            .enable_parallel_crawl
            .lock()
            .expect("parallel crawl lock poisoned")
    }

    pub fn poll_settle_ready(&self, quiet_period: Duration) -> bool {
        let last = *self.last_activity.lock().expect("activity lock poisoned");
        last.elapsed() >= quiet_period
    }

    pub fn sync_from_backend(&self) -> io::Result<Vec<WatcherOutcome>> {
        if self.backend_name().as_deref() == Some("fsevents") && self.root_identity_changed() {
            let outcome = WatcherOutcome::CancelRoot;
            self.apply_watcher_outcome(outcome.clone());
            return Ok(vec![outcome]);
        }

        let outcomes = {
            let slot = self.backend.lock().expect("backend lock poisoned");
            let Some(backend) = slot.as_ref() else {
                return Ok(Vec::new());
            };
            backend.drain_outcomes(self.canonical_path())?
        };

        for outcome in &outcomes {
            self.apply_watcher_outcome(outcome.clone());
        }
        Ok(outcomes)
    }

    pub fn sync_to_now(&self, timeout: Duration) -> io::Result<SyncResult> {
        if self.has_backend() {
            if self.backend_name().as_deref() == Some("fsevents") && self.root_identity_changed() {
                self.apply_watcher_outcome(WatcherOutcome::CancelRoot);
                return Err(io::Error::new(
                    ErrorKind::NotFound,
                    "root dir was removed and replaced",
                ));
            }
            let pending = self.cookie_sync.sync()?;
            let effective_timeout = timeout.max(Duration::from_millis(10));
            let deadline = Instant::now() + effective_timeout;
            loop {
                self.sync_from_backend().map(|_| ())?;
                let now = Instant::now();
                let slice = std::cmp::min(
                    deadline.saturating_duration_since(now),
                    Duration::from_millis(10),
                );
                match pending.wait(slice) {
                    Ok(crate::cookie_sync::SyncWaitOutcome::Observed(result)) => {
                        if self.backend_name().as_deref() == Some("fsevents") {
                            if self.root_identity_changed() {
                                self.apply_watcher_outcome(WatcherOutcome::CancelRoot);
                                return Err(io::Error::new(
                                    ErrorKind::NotFound,
                                    "root dir was removed and replaced",
                                ));
                            }
                            self.view.reconcile_with_disk();
                        }
                        return Ok(result);
                    }
                    Ok(crate::cookie_sync::SyncWaitOutcome::Aborted) => {
                        return Err(io::Error::new(
                            ErrorKind::Interrupted,
                            "syncToNow aborted while waiting for cookie observation",
                        ));
                    }
                    Err(err) if err.kind() == ErrorKind::TimedOut => {
                        if timeout < Duration::from_millis(10) {
                            for cookie_path in pending.cookie_file_names() {
                                self.cookie_sync.notify_cookie(cookie_path);
                            }
                            match pending.wait(Duration::ZERO) {
                                Ok(crate::cookie_sync::SyncWaitOutcome::Observed(result)) => {
                                    if self.backend_name().as_deref() == Some("fsevents") {
                                        if self.root_identity_changed() {
                                            self.apply_watcher_outcome(WatcherOutcome::CancelRoot);
                                            return Err(io::Error::new(
                                                ErrorKind::NotFound,
                                                "root dir was removed and replaced",
                                            ));
                                        }
                                        self.view.reconcile_with_disk();
                                    }
                                    return Ok(result);
                                }
                                Ok(crate::cookie_sync::SyncWaitOutcome::Aborted) => {
                                    return Err(io::Error::new(
                                        ErrorKind::Interrupted,
                                        "syncToNow aborted while waiting for cookie observation",
                                    ));
                                }
                                Err(_) => {}
                            }
                        }
                        if Instant::now() >= deadline {
                            return Err(io::Error::new(
                                ErrorKind::TimedOut,
                                format!(
                                    "syncToNow: timed out waiting for cookie file to be observed by watcher within {} milliseconds",
                                    timeout.as_millis()
                                ),
                            ));
                        }
                        continue;
                    }
                    Err(err) => return Err(err),
                }
            }
        }

        let pending = self.cookie_sync.sync()?;
        let cookie_paths = pending.cookie_file_names().to_vec();
        for cookie_path in cookie_paths {
            self.cookie_sync.notify_cookie(&cookie_path);
        }
        match pending.wait(timeout)? {
            crate::cookie_sync::SyncWaitOutcome::Observed(result) => Ok(result),
            crate::cookie_sync::SyncWaitOutcome::Aborted => Err(io::Error::new(
                ErrorKind::Interrupted,
                "syncToNow aborted while waiting for cookie observation",
            )),
        }
    }

    fn root_identity_changed(&self) -> bool {
        self.root_identity
            .is_some_and(|identity| RootIdentity::for_path(&self.canonical_path) != Some(identity))
    }

    pub fn cookie_sync(&self) -> &CookieSync {
        &self.cookie_sync
    }

    pub fn is_canceled(&self) -> bool {
        *self.canceled.lock().expect("canceled lock poisoned")
    }

    fn cancel(&self) {
        let mut canceled = self.canceled.lock().expect("canceled lock poisoned");
        *canceled = true;
    }

    pub fn cancel_with_failure_reason(&self, reason: String) {
        self.set_failure_reason(Some(reason));
        self.cancel();
    }

    pub fn note_client_activity(&self) {
        *self.last_activity.lock().expect("activity lock poisoned") = Instant::now();
    }

    pub fn should_reap_idle(&self, has_triggers: bool, has_subscribers: bool) -> io::Result<bool> {
        let idle_reap_age = self.idle_reap_age()?;
        if idle_reap_age.is_zero() {
            return Ok(false);
        }

        let now = Instant::now();
        let last_activity = *self.last_activity.lock().expect("activity lock poisoned");
        let mut last_reap = self
            .last_reap_timestamp
            .lock()
            .expect("last reap lock poisoned");

        let should_reap = now > last_activity + idle_reap_age
            && !has_triggers
            && !has_subscribers
            && now > *last_reap;
        *last_reap = now;
        Ok(should_reap)
    }

    pub fn gc_age_seconds(&self) -> io::Result<i64> {
        get_int_with_legacy_fallback(&self.config, "gc_age_seconds", "gc_age", 43_200)
    }

    pub fn gc_interval_seconds(&self) -> io::Result<i64> {
        get_int_with_legacy_fallback(&self.config, "gc_interval_seconds", "gc_interval", 86_400)
    }

    pub fn local_config_object(&self) -> Option<serde_json::Value> {
        self.config.local_object()
    }

    pub fn enforce_unique_subscription_names(&self) -> io::Result<bool> {
        self.config
            .get_bool("enforce_unique_subscription_names", false)
    }

    pub fn set_warning(&self, warning: Option<String>) {
        *self.warning.lock().expect("warning lock poisoned") = warning;
    }

    pub fn warning(&self) -> Option<String> {
        self.warning.lock().expect("warning lock poisoned").clone()
    }

    fn set_permission_warning_from_tree(&self) {
        if self.warning().is_some() {
            return;
        }
        if let Some(path) = first_permission_denied_directory(&self.canonical_path) {
            self.set_warning(Some(format!(
                "opendir({}) -> Permission denied. Marking this portion of the tree deleted\nTo clear this warning, run:\n`watchman watch-del '{}' ; watchman watch-project '{}'`\n",
                path.display(),
                self.canonical_path.display(),
                self.canonical_path.display()
            )));
        }
    }

    fn schedule_recrawl_warning(&self, reason: &str) -> Option<String> {
        let mut count = self
            .recrawl_count
            .lock()
            .expect("recrawl count lock poisoned");
        *count += 1;

        let warning = match self.config.get_bool("suppress_recrawl_warnings", false) {
            Ok(true) => None,
            Ok(false) | Err(_) => Some(format!(
                "Recrawled this watch {} time{}, most recently because:\n{}\
To resolve, please review the information on\n{}#recrawl",
                *count,
                if *count == 1 { "" } else { "s" },
                reason,
                trouble_url()
            )),
        };
        self.set_warning(warning.clone());
        warning
    }

    pub fn set_failure_reason(&self, failure_reason: Option<String>) {
        *self
            .failure_reason
            .lock()
            .expect("failure reason lock poisoned") = failure_reason;
    }

    pub fn failure_reason(&self) -> Option<String> {
        self.failure_reason
            .lock()
            .expect("failure reason lock poisoned")
            .clone()
    }

    fn idle_reap_age(&self) -> io::Result<Duration> {
        Ok(Duration::from_secs(get_nonnegative_u64(
            &self.config,
            "idle_reap_age_seconds",
            "idle_reap_age",
            0,
        )?))
    }
}

#[derive(Clone)]
pub struct RootResolution {
    pub root: Arc<WatchedRoot>,
    pub relative_path: Option<PathBuf>,
}

#[derive(Debug, Default)]
pub struct RootRegistry {
    roots: BTreeMap<PathBuf, Arc<WatchedRoot>>,
    next_root_number: u64,
}

impl RootRegistry {
    pub fn watch_path(&mut self, path: impl AsRef<Path>) -> std::io::Result<Arc<WatchedRoot>> {
        let canonical = canonicalize_path(path.as_ref())?;
        validate_root_admission(&canonical)?;
        self.get_or_create(canonical, "auto")
    }

    pub fn watch_path_with_watcher(
        &mut self,
        path: impl AsRef<Path>,
        watcher: &str,
    ) -> std::io::Result<Arc<WatchedRoot>> {
        let canonical = canonicalize_path(path.as_ref())?;
        validate_root_admission(&canonical)?;
        self.get_or_create(canonical, watcher)
    }

    pub fn watch_project_path(
        &mut self,
        path: impl AsRef<Path>,
    ) -> std::io::Result<RootResolution> {
        let canonical = canonicalize_path(path.as_ref())?;
        if let Some((root, relative_path)) = self
            .find_enclosing_root(&canonical)
            .filter(|(root, _)| !root.is_canceled())
        {
            return Ok(RootResolution {
                root,
                relative_path,
            });
        }

        if let Some(project_root) = find_project_root(&canonical)? {
            validate_root_admission(&project_root)?;
            let root = self.get_or_create(project_root.clone(), "auto")?;
            let relative_path = relative_path(&project_root, &canonical);
            return Ok(RootResolution {
                root,
                relative_path,
            });
        }

        Ok(RootResolution {
            root: {
                validate_root_admission(&canonical)?;
                self.get_or_create(canonical, "auto")?
            },
            relative_path: None,
        })
    }

    pub fn resolve_existing(
        &self,
        path: impl AsRef<Path>,
    ) -> std::io::Result<Option<RootResolution>> {
        let canonical = canonicalize_path(path.as_ref())?;
        Ok(self
            .find_enclosing_root(&canonical)
            .filter(|(root, _)| !root.is_canceled())
            .map(|(root, relative_path)| RootResolution {
                root,
                relative_path,
            }))
    }

    pub fn resolve_exact(&self, path: impl AsRef<Path>) -> std::io::Result<Option<RootResolution>> {
        let canonical = canonicalize_path(path.as_ref())?;
        Ok(self.roots.get(&canonical).and_then(|root| {
            if root.is_canceled() {
                None
            } else {
                Some(RootResolution {
                    root: Arc::clone(root),
                    relative_path: None,
                })
            }
        }))
    }

    pub fn list_roots(&self) -> Vec<PathBuf> {
        self.roots
            .values()
            .filter(|root| !root.is_canceled())
            .map(|root| root.canonical_path().to_path_buf())
            .collect()
    }

    pub fn active_roots(&self) -> Vec<Arc<WatchedRoot>> {
        self.roots
            .values()
            .filter(|root| !root.is_canceled())
            .cloned()
            .collect()
    }

    pub fn remove(&mut self, path: impl AsRef<Path>) -> std::io::Result<Option<Arc<WatchedRoot>>> {
        let canonical = canonicalize_path(path.as_ref())?;
        let key = self
            .find_enclosing_root(&canonical)
            .map(|(root, _)| root.canonical_path().to_path_buf());
        Ok(key.and_then(|root| self.roots.remove(&root)))
    }

    pub fn remove_all(&mut self) -> Vec<PathBuf> {
        let roots = self.list_roots();
        self.roots.clear();
        roots
    }

    fn get_or_create(&mut self, canonical: PathBuf, watcher: &str) -> io::Result<Arc<WatchedRoot>> {
        if let Some(existing) = self.roots.get(&canonical) {
            if !existing.is_canceled() {
                return Ok(Arc::clone(existing));
            }
        }

        let config = Configuration::for_root(&canonical)?;
        validate_ignore_config(&config)?;
        let cache_config = RootCacheConfig::from_config(&config)?;
        let watcher = if watcher == "auto" {
            resolve_configured_watcher(&config, watcher)?
        } else {
            watcher.to_string()
        };
        let case_sensitive = query_case_sensitivity_for_root(&canonical, &config)?;
        let root = Arc::new(WatchedRoot::new(
            canonical.clone(),
            watcher,
            self.allocate_root_number(),
            config,
            cache_config,
            case_sensitive,
        ));
        self.roots.insert(canonical, Arc::clone(&root));
        Ok(root)
    }

    fn allocate_root_number(&mut self) -> u64 {
        let next = if self.next_root_number == 0 {
            1
        } else {
            self.next_root_number
        };
        self.next_root_number = next + 1;
        next
    }

    fn find_enclosing_root(&self, path: &Path) -> Option<(Arc<WatchedRoot>, Option<PathBuf>)> {
        self.roots
            .iter()
            .filter(|(root, _)| path.starts_with(root))
            .max_by_key(|(root, _)| root.components().count())
            .map(|(root, watched)| (Arc::clone(watched), relative_path(root, path)))
    }
}

fn validate_root_admission(canonical: &Path) -> io::Result<()> {
    #[cfg(unix)]
    if canonical.parent().is_none() {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!("cannot watch {}", canonical.display()),
        ));
    }

    let config = Configuration::global()?;
    validate_allowed_fs(canonical, &config)?;
    validate_root_restrictions(canonical, &config)?;
    Ok(())
}

fn first_permission_denied_directory(path: &Path) -> Option<PathBuf> {
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::PermissionDenied => return Some(path.to_path_buf()),
        Err(_) => return None,
    };

    for entry in entries.flatten() {
        let child = entry.path();
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        if let Some(denied) = first_permission_denied_directory(&child) {
            return Some(denied);
        }
    }
    None
}

fn validate_allowed_fs(path: &Path, config: &Configuration) -> io::Result<()> {
    let Some(illegal) = config.get_string_array("illegal_fstypes")? else {
        return Ok(());
    };
    let detected = detect_filesystem_type(path)?;
    if illegal.iter().any(|name| name == &detected) {
        let advice = config.get_string(
            "illegal_fstypes_advice",
            "relocate the dir to an allowed filesystem type",
        )?;
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "path uses the \"{detected}\" filesystem and is disallowed by global config illegal_fstypes: {advice}"
            ),
        ));
    }
    Ok(())
}

fn validate_root_restrictions(path: &Path, config: &Configuration) -> io::Result<()> {
    let computed = config.compute_root_files()?;
    if !computed.enforcing {
        return Ok(());
    }

    let root_files = computed.root_files;
    if root_files.iter().any(|name| path.join(name).exists()) {
        return Ok(());
    }

    let cfg_path = config
        .global_config_file_path()?
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| default_global_config_path().display().to_string());
    let listed = root_files
        .iter()
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join(", ");
    Err(io::Error::new(
        ErrorKind::PermissionDenied,
        format!(
            "Your watchman administrator has configured watchman to prevent watching path `{}`.  None of the files listed in global config root_files are present and enforce_root_files is set to true.  root_files is defined by the `{cfg_path}` config file and includes {listed}.  One or more of these files must be present in order to allow a watch.  Try pulling and checking out a newer version of the project?",
            path.display()
        ),
    ))
}

fn validate_ignore_config(config: &Configuration) -> io::Result<()> {
    get_ignore_config_array(config, "ignore_vcs")?;
    get_ignore_config_array(config, "ignore_dirs")?;
    Ok(())
}

fn get_ignore_config_array(config: &Configuration, name: &str) -> io::Result<()> {
    config.get_string_array(name).map(|_| ()).map_err(|_| {
        io::Error::new(
            ErrorKind::InvalidData,
            format!("{name} must be an array of strings"),
        )
    })
}

fn ignore_rules_for_config(config: &Configuration) -> io::Result<IgnoreRules> {
    const DEFAULT_IGNORE_VCS: &[&str] = &[".git", ".svn", ".hg", ".jj"];

    let ignored_dirs = config
        .get_string_array("ignore_dirs")?
        .unwrap_or_default()
        .into_iter()
        .map(|entry| normalize_ignore_entry(&entry))
        .filter(|path| !path.as_os_str().is_empty())
        .collect();
    let ignored_vcs_dirs = config
        .get_string_array("ignore_vcs")?
        .unwrap_or_else(|| {
            DEFAULT_IGNORE_VCS
                .iter()
                .map(|entry| (*entry).to_string())
                .collect()
        })
        .into_iter()
        .map(|entry| normalize_ignore_entry(&entry))
        .filter(|path| !path.as_os_str().is_empty())
        .collect();

    Ok(IgnoreRules::new(ignored_dirs, ignored_vcs_dirs))
}

fn normalize_ignore_entry(entry: &str) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in Path::new(&entry.replace('\\', "/")).components() {
        match component {
            std::path::Component::Normal(part) => normalized.push(part),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {}
        }
    }
    normalized
}

fn relative_path(root: &Path, path: &Path) -> Option<PathBuf> {
    let rel = path.strip_prefix(root).ok()?;
    if rel.as_os_str().is_empty() {
        None
    } else {
        Some(rel.components().collect())
    }
}

fn canonicalize_path(path: &Path) -> std::io::Result<PathBuf> {
    std::fs::canonicalize(preferred_input_path(path))
}

#[cfg(target_os = "macos")]
fn preferred_input_path(path: &Path) -> PathBuf {
    rewrite_private_var_alias(path)
}

#[cfg(target_os = "macos")]
fn rewrite_private_var_alias(path: &Path) -> PathBuf {
    let original_text = path.to_string_lossy();
    if original_text.starts_with("/var/") {
        return PathBuf::from(original_text.replacen("/var/", "/private/var/", 1));
    }
    path.to_path_buf()
}

#[cfg(not(target_os = "macos"))]
fn preferred_input_path(path: &Path) -> PathBuf {
    path.to_path_buf()
}

fn find_project_root(path: &Path) -> io::Result<Option<PathBuf>> {
    let root_files = Configuration::global()?.compute_root_files()?.root_files;
    let mut current = Some(path);
    while let Some(candidate) = current {
        if root_files.iter().any(|name| candidate.join(name).exists()) {
            return Ok(Some(candidate.to_path_buf()));
        }
        current = candidate.parent();
    }
    Ok(None)
}

fn get_nonnegative_u64(
    config: &Configuration,
    primary: &str,
    legacy: &str,
    default: u64,
) -> io::Result<u64> {
    let value = if config.has_local(primary)
        || (!config.has_local(legacy) && config.has_global(primary)?)
    {
        config.get_int(primary, default as i64)?
    } else {
        config.get_int(legacy, default as i64)?
    };
    if value < 0 {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "Expected config value {} to be a non-negative integer",
                primary
            ),
        ));
    }
    Ok(value as u64)
}

fn get_int_with_legacy_fallback(
    config: &Configuration,
    primary: &str,
    legacy: &str,
    default: i64,
) -> io::Result<i64> {
    if config.has_local(primary) || (!config.has_local(legacy) && config.has_global(primary)?) {
        config.get_int(primary, default)
    } else {
        config.get_int(legacy, default)
    }
}

fn usize_from_nonnegative_u64(name: &str, value: u64) -> io::Result<usize> {
    usize::try_from(value).map_err(|_| {
        io::Error::new(
            ErrorKind::InvalidData,
            format!("Expected config value {name} to fit within usize"),
        )
    })
}

fn trouble_url() -> String {
    std::env::var("WATCHMAN_TROUBLE_URL").unwrap_or_else(|_| {
        "https://facebook.github.io/watchman/docs/troubleshooting.html".to_string()
    })
}

fn query_case_sensitivity_for_root(path: &Path, _config: &Configuration) -> io::Result<bool> {
    detect_case_sensitivity(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_root(name: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time went backwards")
            .as_nanos();
        let nonce = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("watchman-root-{name}-{unique}-{nonce}"));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn configured_watcher_defaults_when_missing() {
        let root = temp_root("watcher-missing");
        let config = Configuration::for_root(&root).unwrap();

        assert_eq!(
            resolve_configured_watcher(&config, "auto").unwrap(),
            default_watcher()
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn configured_watcher_maps_auto_to_platform_default() {
        let root = temp_root("watcher-auto");
        fs::write(root.join(".watchmanconfig"), r#"{"watcher":"auto"}"#).unwrap();
        let config = Configuration::for_root(&root).unwrap();

        assert_eq!(
            resolve_configured_watcher(&config, "auto").unwrap(),
            default_watcher()
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn configured_watcher_preserves_config_key_for_type_errors() {
        let root = temp_root("watcher-type-error");
        fs::write(root.join(".watchmanconfig"), r#"{"watcher":true}"#).unwrap();
        let config = Configuration::for_root(&root).unwrap();

        let err = resolve_configured_watcher(&config, "auto").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(err.to_string().contains("watcher"));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn new_roots_validate_watcher_from_root_config() {
        let root = temp_root("watcher-invalid-config");
        fs::write(root.join(".watchmanconfig"), r#"{"watcher":"bogus"}"#).unwrap();

        let canonical = canonicalize_path(&root).unwrap();
        let mut registry = RootRegistry::default();
        let err = registry.get_or_create(canonical, "auto").unwrap_err();

        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(err.to_string().contains(WATCHER_CONFIG_KEY));
        assert!(err.to_string().contains("bogus"));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn new_roots_reject_known_but_unimplemented_watcher_backends() {
        for watcher in ["kqueue", "eden", "win32"] {
            let root = temp_root(watcher);
            fs::write(
                root.join(".watchmanconfig"),
                format!(r#"{{"watcher":"{watcher}"}}"#),
            )
            .unwrap();

            let canonical = canonicalize_path(&root).unwrap();
            let mut registry = RootRegistry::default();
            let err = registry.get_or_create(canonical, "auto").unwrap_err();

            assert_eq!(err.kind(), ErrorKind::Unsupported);
            assert!(
                err.to_string()
                    .contains(&format!("unsupported watcher backend `{watcher}`"))
            );

            let _ = fs::remove_dir_all(root);
        }
    }

    #[test]
    fn get_or_create_reuses_active_root_after_config_changes() {
        let root = temp_root("stable-root");
        fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

        let canonical = canonicalize_path(&root).unwrap();
        let mut registry = RootRegistry::default();
        let initial = registry.get_or_create(canonical.clone(), "auto").unwrap();

        fs::write(root.join(".watchmanconfig"), r#"{"watcher":"bogus"}"#).unwrap();

        let reused = registry.get_or_create(canonical, "auto").unwrap();
        assert!(Arc::ptr_eq(&initial, &reused));
        assert_eq!(reused.watcher(), initial.watcher());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn get_or_create_reloads_config_for_recreated_root() {
        let root = temp_root("recreated-root");
        fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

        let canonical = canonicalize_path(&root).unwrap();
        let mut registry = RootRegistry::default();
        let initial = registry.get_or_create(canonical.clone(), "auto").unwrap();
        initial.cancel();

        fs::write(root.join(".watchmanconfig"), r#"{"watcher":"bogus"}"#).unwrap();

        let err = registry.get_or_create(canonical, "auto").unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(err.to_string().contains("bogus"));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn root_cache_config_uses_defaults() {
        let root = temp_root("cache-defaults");
        fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

        let config = Configuration::for_root(&root).unwrap();
        let cache_config = RootCacheConfig::from_config(&config).unwrap();
        assert_eq!(cache_config, RootCacheConfig::default());

        let watched = WatchedRoot::new(
            root.clone(),
            "inotify",
            1,
            config,
            cache_config.clone(),
            true,
        );
        assert_eq!(watched.cache_config(), &cache_config);
        assert_eq!(
            watched.expensive_field_caches().sha1hex_stats().max_items,
            DEFAULT_CONTENT_HASH_MAX_ITEMS
        );
        assert_eq!(
            watched
                .expensive_field_caches()
                .symlink_target_stats()
                .max_items,
            DEFAULT_SYMLINK_TARGET_MAX_ITEMS
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn root_cache_config_reads_explicit_values_and_zero_disables_cache_limits() {
        let root = temp_root("cache-explicit-values");
        fs::write(
            root.join(".watchmanconfig"),
            concat!(
                "{",
                "\"content_hash_max_items\":0,",
                "\"content_hash_negative_cache_ttl_ms\":7,",
                "\"content_hash_warming\":true,",
                "\"content_hash_max_warm_per_settle\":9,",
                "\"content_hash_warm_wait_before_settle\":true,",
                "\"symlink_target_max_items\":11",
                "}",
            ),
        )
        .unwrap();

        let config = Configuration::for_root(&root).unwrap();
        let cache_config = RootCacheConfig::from_config(&config).unwrap();
        assert_eq!(
            cache_config,
            RootCacheConfig {
                content_hash_max_items: 0,
                content_hash_negative_cache_ttl: Duration::from_millis(7),
                content_hash_warming: true,
                content_hash_max_warm_per_settle: 9,
                content_hash_warm_wait_before_settle: true,
                symlink_target_max_items: 11,
            }
        );

        let watched = WatchedRoot::new(
            root.clone(),
            "inotify",
            1,
            config,
            cache_config.clone(),
            true,
        );
        assert_eq!(
            watched.expensive_field_caches().sha1hex_stats().max_items,
            0
        );
        assert_eq!(
            watched
                .expensive_field_caches()
                .symlink_target_stats()
                .max_items,
            11
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn root_cache_config_rejects_negative_integer_values() {
        let root = temp_root("cache-negative");
        fs::write(
            root.join(".watchmanconfig"),
            r#"{"content_hash_negative_cache_ttl_ms":-1}"#,
        )
        .unwrap();

        let config = Configuration::for_root(&root).unwrap();
        let err = RootCacheConfig::from_config(&config).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(
            err.to_string()
                .contains("content_hash_negative_cache_ttl_ms")
        );
        assert!(err.to_string().contains("non-negative integer"));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn root_cache_config_rejects_wrong_types() {
        let root = temp_root("cache-wrong-types");
        fs::write(
            root.join(".watchmanconfig"),
            concat!(
                "{",
                "\"content_hash_max_items\":true,",
                "\"content_hash_warming\":\"yes\"",
                "}",
            ),
        )
        .unwrap();

        let config = Configuration::for_root(&root).unwrap();
        let err = RootCacheConfig::from_config(&config).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(err.to_string().contains("content_hash_max_items"));
        assert!(err.to_string().contains("an integer"));

        fs::write(
            root.join(".watchmanconfig"),
            r#"{"content_hash_warming":"yes"}"#,
        )
        .unwrap();
        let config = Configuration::for_root(&root).unwrap();
        let err = RootCacheConfig::from_config(&config).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(err.to_string().contains("content_hash_warming"));
        assert!(err.to_string().contains("a boolean"));

        let _ = fs::remove_dir_all(root);
    }
}
</file>

<file path="crates/watchman/src/lib.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Watchman-compatible daemon, diagnostics, and compatibility exports.
//!
//! The independent [`watchman_client`] crate owns the Rust client API. This
//! crate temporarily re-exports its client types, modules, prelude, and macro
//! so existing `watchman::...` imports continue to compile during migration.
//! New client applications should depend on `watchman-client` directly.

pub mod args;
pub mod audit;
pub mod config;
pub mod cookie_sync;
pub mod daemon;
pub mod debug_cmds;
pub mod delegate;
pub mod diag;
pub use watchman_client::expr;
pub use watchman_client::fields;
pub mod fs_detect;
pub mod logging;
#[cfg(windows)]
pub mod named_pipe;
#[cfg(not(windows))]
mod named_pipe;
pub use watchman_client::pdu;
pub mod persistence;
pub mod poison;
pub mod process_lock;
pub mod protocol;
pub mod query;
pub mod rage;
pub mod root;
pub mod saved_state;
pub mod scm;
pub mod session;
pub mod signals;
#[cfg(unix)]
pub mod socket_perms;
pub mod state;
pub mod subscription;
#[doc(hidden)]
pub mod test_support;
pub mod trigger;
pub mod view;
pub mod watcher;
pub mod watcher_fsevents;
pub mod watcher_linux;

pub(crate) const PACKAGE_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const BUILDINFO: &str = match option_env!("WATCHMAN_BUILDINFO") {
    Some(buildinfo) => buildinfo,
    None => concat!(env!("CARGO_PKG_VERSION"), "-dev"),
};

pub use watchman_client::query_result_type;
pub use watchman_client::{
    CanonicalPath, Client, ConnectionLost, Connector, Endpoint, Error, ResolvedRoot, Subscription,
    SubscriptionData, Value,
};

/// `use watchman::prelude::*` for convenient access to the types
/// provided by this crate.
pub mod prelude {
    pub use watchman_client::prelude::*;
}
</file>

<file path="crates/watchman/src/query.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use std::{
    collections::{HashMap, HashSet},
    os::unix::fs::{FileTypeExt, MetadataExt},
};

use serde_json::Value;
use serde_json::json;
use sha1::{Digest, Sha1};

use pcre2::bytes::RegexBuilder;

use crate::state::{ParsedClock, parse_clock};
use crate::view::{ExpensiveFieldCacheKey, FileRecord, InMemoryView, QuerySnapshot};

#[derive(Clone, Debug)]
struct ParsedPath {
    path: PathBuf,
    depth: i64,
}

#[derive(Clone, Copy, Debug)]
struct GlobOptions {
    noescape: bool,
    include_dotfiles: bool,
    case_sensitive: bool,
}

#[derive(Clone, Debug)]
enum QuerySince {
    Clock(String),
    Timestamp(i64),
}

#[derive(Clone, Copy, Debug)]
enum SinceField {
    ObservedClock,
    CreatedClock,
    ModifiedTime,
    ChangedTime,
}

#[derive(Clone, Debug)]
enum QueryExpression {
    True,
    False,
    Exists,
    Name {
        paths: Vec<String>,
        wholename: bool,
        case_insensitive: bool,
    },
    Match {
        pattern: String,
        wholename: bool,
        options: GlobOptions,
    },
    Pcre {
        regex: PcreRegex,
        wholename: bool,
    },
    DirName {
        path: PathBuf,
        depth: RelOp,
        case_insensitive: bool,
    },
    Type(FileTypeTerm),
    Size(RelOp),
    Empty,
    Suffix(Vec<String>),
    Since {
        value: QuerySince,
        field: SinceField,
    },
    AllOf(Vec<QueryExpression>),
    AnyOf(Vec<QueryExpression>),
    Not(Box<QueryExpression>),
}

#[derive(Clone, Debug)]
struct PcreRegex {
    pattern: String,
    caseless: bool,
}

#[derive(Clone, Copy, Debug)]
enum FileTypeTerm {
    Block,
    Char,
    Directory,
    File,
    Symlink,
    Fifo,
    Socket,
    Door,
}

#[derive(Clone, Copy, Debug)]
enum RelOp {
    Eq(u64),
    Ne(u64),
    Gt(u64),
    Ge(u64),
    Lt(u64),
    Le(u64),
}

#[derive(Clone, Debug)]
struct ParsedQuery {
    fields: Vec<String>,
    since: Option<QuerySince>,
    relative_root: Option<PathBuf>,
    request_id: Option<String>,
    empty_on_fresh_instance: bool,
    dedup_results: bool,
    glob: Option<Vec<String>>,
    glob_options: GlobOptions,
    path: Option<Vec<ParsedPath>>,
    suffix: Option<Vec<String>>,
    expression: Option<QueryExpression>,
    lock_timeout: Option<u64>,
    always_include_directories: bool,
    omit_changed_files: bool,
}

const DEFAULT_QUERY_FIELDS: [&str; 5] = ["name", "exists", "new", "size", "mode"];
const DEFAULT_QUERY_LOCK_TIMEOUT_MS: u64 = 60_000;

pub fn execute_query(
    view: Arc<InMemoryView>,
    query: &serde_json::Value,
    saved_state_info: Option<Value>,
    cookie_files: &[PathBuf],
    scm_changed_files: Option<&BTreeSet<PathBuf>>,
    scm_always_include_directories_supported: bool,
) -> serde_json::Value {
    let mut parsed = match parse_query(
        query,
        view.case_sensitive(),
        saved_state_info.is_some() || scm_changed_files.is_some(),
    ) {
        Ok(parsed) => parsed,
        Err(error) => return query_parse_error(&error),
    };
    if let Some(request_id) = parsed.request_id.as_deref() {
        let _ = crate::logging::write_log(
            crate::logging::LogLevel::Debug,
            &format!("request_id = {request_id}"),
        );
    }
    let lock_timeout = parsed.lock_timeout.unwrap_or(DEFAULT_QUERY_LOCK_TIMEOUT_MS);

    let mut snapshot = match view.query_snapshot_with_timeout(
        query_since_clock(&parsed.since),
        Duration::from_millis(lock_timeout),
    ) {
        Ok(snapshot) => snapshot,
        Err(error) => return query_exec_error(&error.to_string()),
    };
    if let Err(error) = resolve_relative_root(&snapshot, &mut parsed) {
        return query_exec_error(&error);
    }
    if matches!(parsed.since, Some(QuerySince::Timestamp(_))) {
        snapshot.is_fresh_instance = false;
        snapshot.since_tick = None;
    }
    let files = if parsed.omit_changed_files
        || (snapshot.is_fresh_instance && parsed.empty_on_fresh_instance)
    {
        vec![]
    } else {
        render_files(
            &snapshot,
            &parsed,
            scm_changed_files,
            scm_always_include_directories_supported,
        )
    };

    json!({
        "version": crate::PACKAGE_VERSION,
        "is_fresh_instance": snapshot.is_fresh_instance,
        "clock": snapshot.current_clock,
        "files": files,
        "debug": {
            "cookie_files": cookie_files,
        }
    })
}

pub fn parse_query_sync_timeout(query: &Value) -> Result<Option<u64>, String> {
    let query_obj = query
        .as_object()
        .ok_or_else(|| "query must be an object".to_string())?;
    parse_nonnegative_integer(query_obj.get("sync_timeout"), "sync_timeout")
}

fn parse_query(
    query: &Value,
    default_case_sensitive: bool,
    allow_scm_since: bool,
) -> Result<ParsedQuery, String> {
    let query_obj = query
        .as_object()
        .ok_or_else(|| "query must be an object".to_string())?;

    let fields = parse_fields(query_obj.get("fields"))?;
    let since = parse_since(query_obj.get("since"), allow_scm_since)?;
    let relative_root = parse_relative_root(query_obj.get("relative_root"))?;
    let request_id = parse_request_id(query_obj.get("request_id"))?;
    let empty_on_fresh_instance = parse_bool_param(
        query_obj.get("empty_on_fresh_instance"),
        "empty_on_fresh_instance",
    )?
    .unwrap_or(false);
    let case_sensitive = parse_bool_param(query_obj.get("case_sensitive"), "case_sensitive")?
        .unwrap_or(default_case_sensitive);
    let mut dedup_results =
        parse_bool_param(query_obj.get("dedup_results"), "dedup_results")?.unwrap_or(false);

    let glob = parse_glob(query_obj.get("glob"))?;
    let glob_options = GlobOptions {
        noescape: parse_bool_param(query_obj.get("glob_noescape"), "glob_noescape")?
            .unwrap_or(false),
        include_dotfiles: parse_bool_param(
            query_obj.get("glob_includedotfiles"),
            "glob_includedotfiles",
        )?
        .unwrap_or(false),
        case_sensitive,
    };

    let suffix = parse_suffix_generator(query_obj.get("suffix"), glob.as_ref())?;
    if glob.is_some() || suffix.is_some() {
        dedup_results = true;
    }
    let _ = parse_nonnegative_integer(query_obj.get("sync_timeout"), "sync_timeout")?;
    let lock_timeout = parse_nonnegative_integer(query_obj.get("lock_timeout"), "lock_timeout")?;
    let always_include_directories = parse_bool_param(
        query_obj.get("always_include_directories"),
        "always_include_directories",
    )?
    .unwrap_or(false);
    let omit_changed_files =
        parse_bool_param(query_obj.get("omit_changed_files"), "omit_changed_files")?
            .unwrap_or(false);

    Ok(ParsedQuery {
        fields,
        since,
        relative_root,
        request_id,
        empty_on_fresh_instance,
        dedup_results,
        glob,
        glob_options,
        path: parse_path_generator(query_obj.get("path"))?,
        suffix,
        expression: parse_expression(query_obj.get("expression"), case_sensitive)?,
        lock_timeout,
        always_include_directories,
        omit_changed_files,
    })
}

fn parse_fields(fields: Option<&Value>) -> Result<Vec<String>, String> {
    let mut parsed = Vec::new();
    let entries = match fields {
        Some(value) => value
            .as_array()
            .ok_or_else(|| "query fields must be an array".to_string())?,
        None => {
            parsed.extend(DEFAULT_QUERY_FIELDS.iter().map(|field| field.to_string()));
            return Ok(parsed);
        }
    };

    parsed.reserve(entries.len());
    for entry in entries {
        let field = entry
            .as_str()
            .ok_or_else(|| "field names must be strings".to_string())?;
        match field {
            "name" | "exists" | "new" | "size" | "mode" | "uid" | "gid" | "mtime" | "mtime_ms"
            | "mtime_us" | "mtime_ns" | "mtime_f" | "ctime" | "ctime_ms" | "ctime_us"
            | "ctime_ns" | "ctime_f" | "atime" | "atime_ms" | "atime_us" | "atime_ns"
            | "atime_f" | "ino" | "dev" | "nlink" | "type" | "cclock" | "oclock"
            | "symlink_target" | "content.sha1hex" => parsed.push(field.to_string()),
            _ => return Err(format!("unknown field name '{}'", field)),
        }
    }
    Ok(parsed)
}

fn parse_since(since: Option<&Value>, allow_scm_since: bool) -> Result<Option<QuerySince>, String> {
    match since {
        None => Ok(None),
        Some(Value::String(clock)) => Ok(Some(QuerySince::Clock(clock.to_string()))),
        Some(Value::Number(number)) => number
            .as_i64()
            .map(QuerySince::Timestamp)
            .map(Some)
            .ok_or_else(|| "invalid value for 'since'".to_string()),
        Some(Value::Object(_)) if allow_scm_since => Ok(None),
        Some(_) => Err("invalid value for 'since'".to_string()),
    }
}

fn parse_relative_root(relative_root: Option<&Value>) -> Result<Option<PathBuf>, String> {
    match relative_root {
        None => Ok(None),
        Some(Value::String(path)) => Ok(normalize_relative_root(path)),
        Some(_) => Err("'relative_root' must be a string".to_string()),
    }
}

fn parse_request_id(request_id: Option<&Value>) -> Result<Option<String>, String> {
    match request_id {
        None => Ok(None),
        Some(Value::String(request_id)) => Ok(Some(request_id.clone())),
        Some(_) => Err("'request_id' must be a string".to_string()),
    }
}

fn normalize_relative_root(path: &str) -> Option<PathBuf> {
    let mut normalized = PathBuf::new();
    for component in Path::new(&path.replace('\\', "/")).components() {
        match component {
            std::path::Component::Normal(part) => normalized.push(part),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {}
        }
    }

    if normalized.as_os_str().is_empty() {
        None
    } else {
        Some(normalized)
    }
}

fn parse_bool_param(value: Option<&Value>, name: &str) -> Result<Option<bool>, String> {
    match value {
        None => Ok(None),
        Some(Value::Bool(flag)) => Ok(Some(*flag)),
        Some(_) => Err(format!("{} must be a boolean", name)),
    }
}

fn parse_nonnegative_integer(value: Option<&Value>, name: &str) -> Result<Option<u64>, String> {
    let Some(value) = value else {
        return Ok(None);
    };

    let Some(number) = value.as_i64() else {
        return Err(format!("{} must be an integer value >= 0", name));
    };
    if number < 0 {
        return Err(format!("{} must be an integer value >= 0", name));
    }
    Ok(Some(number as u64))
}

fn parse_glob(glob: Option<&Value>) -> Result<Option<Vec<String>>, String> {
    let Some(glob) = glob else {
        return Ok(None);
    };
    let entries = glob
        .as_array()
        .ok_or_else(|| "'glob' must be an array".to_string())?;
    let mut parsed = Vec::with_capacity(entries.len());
    for entry in entries {
        let pattern = entry
            .as_str()
            .ok_or_else(|| "expected json string object for glob entry".to_string())?;
        if Path::new(pattern).is_absolute() || pattern.starts_with("//") {
            return Err(format!(
                "glob `{}` is an absolute path.  All globs must be relative paths!",
                pattern
            ));
        }
        parsed.push(pattern.to_string());
    }
    Ok(Some(parsed))
}

fn parse_path_generator(path: Option<&Value>) -> Result<Option<Vec<ParsedPath>>, String> {
    let Some(path) = path else {
        return Ok(None);
    };
    let entries = path
        .as_array()
        .ok_or_else(|| "'path' must be an array".to_string())?;

    let mut parsed = Vec::with_capacity(entries.len());
    for entry in entries {
        if let Some(path) = entry.as_str() {
            parsed.push(ParsedPath {
                path: PathBuf::from(path.replace('\\', "/")),
                depth: -1,
            });
            continue;
        }

        let Some(entry_obj) = entry.as_object() else {
            return Err("expected object with 'path' and 'depth' properties".to_string());
        };
        let path = entry_obj
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| "expected object with 'path' and 'depth' properties".to_string())?;
        let depth = match entry_obj.get("depth") {
            None => -1,
            Some(Value::Number(number)) => number
                .as_i64()
                .ok_or_else(|| "path.depth must be an integer".to_string())?,
            Some(_) => return Err("path.depth must be an integer".to_string()),
        };
        parsed.push(ParsedPath {
            path: PathBuf::from(path.replace('\\', "/")),
            depth,
        });
    }
    Ok(Some(parsed))
}

fn parse_suffix_generator(
    suffix: Option<&Value>,
    glob: Option<&Vec<String>>,
) -> Result<Option<Vec<String>>, String> {
    let Some(suffix) = suffix else {
        return Ok(None);
    };
    if glob.is_some() {
        return Err("'suffix' cannot be used together with the 'glob' generator".to_string());
    }

    let suffix_values: Vec<&Value> = match suffix {
        Value::String(_) => vec![suffix],
        Value::Array(entries) => entries.iter().collect(),
        _ => {
            return Err("'suffix' must be a string or an array of strings".to_string());
        }
    };

    let mut parsed = Vec::with_capacity(suffix_values.len());
    for entry in suffix_values {
        parsed.push(
            entry
                .as_str()
                .ok_or_else(|| "'suffix' must be a string or an array of strings".to_string())?
                .to_ascii_lowercase(),
        );
    }
    Ok(Some(parsed))
}

fn parse_expression(
    expression: Option<&Value>,
    query_case_sensitive: bool,
) -> Result<Option<QueryExpression>, String> {
    let Some(expression) = expression else {
        return Ok(None);
    };
    Ok(Some(parse_expression_term(
        expression,
        query_case_sensitive,
    )?))
}

fn parse_expression_term(
    expression: &Value,
    query_case_sensitive: bool,
) -> Result<QueryExpression, String> {
    if let Some(term) = expression.as_str() {
        return match term {
            "true" => Ok(QueryExpression::True),
            "false" => Ok(QueryExpression::False),
            "exists" => Ok(QueryExpression::Exists),
            "empty" => Ok(QueryExpression::Empty),
            "type" => Err("\"type\" term requires a type string parameter".to_string()),
            "name" | "iname" | "match" | "imatch" | "pcre" | "ipcre" | "dirname" | "idirname"
            | "size" | "suffix" | "since" | "allof" | "anyof" | "not" => {
                let effective_term = if term == "name" && !query_case_sensitive {
                    "iname"
                } else {
                    term
                };
                Err(format!("Expected array for '{}' term", effective_term))
            }
            unknown => Err(format!("unknown expression term '{}'", unknown)),
        };
    }

    let terms = expression
        .as_array()
        .ok_or_else(|| "invalid expression".to_string())?;
    let operator = terms
        .first()
        .and_then(Value::as_str)
        .ok_or_else(|| "invalid expression".to_string())?;

    match operator {
        "allof" => Ok(QueryExpression::AllOf(parse_expression_list(
            &terms[1..],
            query_case_sensitive,
        )?)),
        "anyof" => Ok(QueryExpression::AnyOf(parse_expression_list(
            &terms[1..],
            query_case_sensitive,
        )?)),
        "not" => Ok(QueryExpression::Not(Box::new(parse_expression_term(
            terms
                .get(1)
                .ok_or_else(|| "invalid expression".to_string())?,
            query_case_sensitive,
        )?))),
        "name" => parse_name_expression(terms, !query_case_sensitive),
        "iname" => parse_name_expression(terms, true),
        "match" => parse_match_expression(terms, !query_case_sensitive),
        "imatch" => parse_match_expression(terms, true),
        "pcre" => parse_pcre_expression(terms, !query_case_sensitive, "pcre"),
        "ipcre" => parse_pcre_expression(terms, true, "ipcre"),
        "dirname" => parse_dirname_expression(terms, !query_case_sensitive),
        "idirname" => parse_dirname_expression(terms, true),
        "type" => parse_type_expression(terms),
        "size" => parse_size_expression(terms),
        "suffix" => parse_suffix_expression(terms),
        "since" => parse_since_expression(terms),
        "empty" => Ok(QueryExpression::Empty),
        "exists" => Ok(QueryExpression::Exists),
        unknown => Err(format!("unknown expression term '{}'", unknown)),
    }
}

fn parse_expression_list(
    terms: &[Value],
    query_case_sensitive: bool,
) -> Result<Vec<QueryExpression>, String> {
    let mut parsed = Vec::with_capacity(terms.len());
    for term in terms {
        parsed.push(parse_expression_term(term, query_case_sensitive)?);
    }
    Ok(parsed)
}

fn parse_name_expression(
    terms: &[Value],
    case_insensitive: bool,
) -> Result<QueryExpression, String> {
    let which = if case_insensitive { "iname" } else { "name" };
    if !(2..=3).contains(&terms.len()) {
        return Err(format!("Invalid number of arguments for '{}' term", which));
    }

    let names_value = terms
        .get(1)
        .ok_or_else(|| format!("Invalid number of arguments for '{}' term", which))?;
    let wholename = match terms.get(2) {
        None => false,
        Some(Value::String(scope)) if scope == "basename" => false,
        Some(Value::String(scope)) if scope == "wholename" => true,
        Some(Value::String(scope)) => {
            return Err(format!(
                "Invalid scope '{}' for {} expression",
                scope, which
            ));
        }
        Some(_) => {
            return Err(format!("Argument 3 to '{}' must be a string", which));
        }
    };
    let paths = if let Some(name) = names_value.as_str() {
        vec![normalize_name_pattern(name, case_insensitive)]
    } else {
        names_value
            .as_array()
            .ok_or_else(|| {
                format!(
                    "Argument 2 to '{}' must be either a string or an array of string",
                    which
                )
            })?
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .ok_or_else(|| {
                        format!(
                            "Argument 2 to '{}' must be either a string or an array of string",
                            which
                        )
                    })
                    .map(|name| normalize_name_pattern(name, case_insensitive))
            })
            .collect::<Result<Vec<_>, _>>()?
    };
    Ok(QueryExpression::Name {
        paths,
        wholename,
        case_insensitive,
    })
}

fn parse_suffix_expression(terms: &[Value]) -> Result<QueryExpression, String> {
    let value = terms
        .get(1)
        .ok_or_else(|| "invalid expression".to_string())?;
    let suffixes = if let Some(suffix) = value.as_str() {
        vec![suffix.to_string()]
    } else {
        value
            .as_array()
            .ok_or_else(|| "invalid expression".to_string())?
            .iter()
            .map(|entry| {
                entry
                    .as_str()
                    .ok_or_else(|| "invalid expression".to_string())
                    .map(str::to_string)
            })
            .collect::<Result<Vec<_>, _>>()?
    };
    Ok(QueryExpression::Suffix(suffixes))
}

fn parse_match_expression(
    terms: &[Value],
    case_insensitive: bool,
) -> Result<QueryExpression, String> {
    let pattern = terms
        .get(1)
        .and_then(Value::as_str)
        .ok_or_else(|| "invalid expression".to_string())?;
    let scope = terms.get(2).and_then(Value::as_str).unwrap_or("basename");
    let wholename = match scope {
        "basename" => false,
        "wholename" => true,
        _ => return Err("invalid expression".to_string()),
    };
    let options = parse_match_options(terms.get(3), case_insensitive)?;
    if terms.len() > 4 {
        return Err("invalid expression".to_string());
    }
    Ok(QueryExpression::Match {
        pattern: pattern.to_string(),
        wholename,
        options,
    })
}

fn parse_match_options(
    options: Option<&Value>,
    case_insensitive: bool,
) -> Result<GlobOptions, String> {
    let Some(options) = options else {
        return Ok(GlobOptions {
            noescape: false,
            include_dotfiles: false,
            case_sensitive: !case_insensitive,
        });
    };
    let options = options
        .as_object()
        .ok_or_else(|| "invalid expression".to_string())?;
    Ok(GlobOptions {
        noescape: parse_bool_param(options.get("noescape"), "noescape")
            .map_err(|_| "invalid expression".to_string())?
            .unwrap_or(false),
        include_dotfiles: parse_bool_param(options.get("includedotfiles"), "includedotfiles")
            .map_err(|_| "invalid expression".to_string())?
            .unwrap_or(false),
        case_sensitive: !case_insensitive,
    })
}

fn parse_pcre_expression(
    terms: &[Value],
    caseless: bool,
    operator: &str,
) -> Result<QueryExpression, String> {
    let pattern = terms
        .get(1)
        .and_then(Value::as_str)
        .ok_or_else(|| "invalid expression".to_string())?;
    let scope = terms.get(2).and_then(Value::as_str).unwrap_or("basename");
    let wholename = match scope {
        "basename" => false,
        "wholename" => true,
        _ => return Err("invalid expression".to_string()),
    };

    let mut builder = RegexBuilder::new();
    builder.caseless(caseless);
    if let Err(err) = builder.build(pattern) {
        if let Some(offset) = err.offset() {
            return Err(format!(
                "invalid {operator}: code {} at offset {} in {}",
                err.code(),
                offset,
                pattern
            ));
        }
        return Err(format!("invalid {operator}: {err}"));
    }

    Ok(QueryExpression::Pcre {
        regex: PcreRegex {
            pattern: pattern.to_string(),
            caseless,
        },
        wholename,
    })
}

fn parse_dirname_expression(
    terms: &[Value],
    case_insensitive: bool,
) -> Result<QueryExpression, String> {
    let path = terms
        .get(1)
        .and_then(Value::as_str)
        .ok_or_else(|| "invalid expression".to_string())?;
    let depth = match terms.get(2) {
        None => RelOp::Ge(0),
        Some(value) => parse_dirname_depth(value)?,
    };
    Ok(QueryExpression::DirName {
        path: PathBuf::from(path),
        depth,
        case_insensitive,
    })
}

fn parse_dirname_depth(value: &Value) -> Result<RelOp, String> {
    let terms = value
        .as_array()
        .ok_or_else(|| "invalid expression".to_string())?;
    if terms.len() == 3 && terms[0].as_str() == Some("depth") {
        return parse_relop_terms(&terms[1], &terms[2]);
    }
    Err("invalid expression".to_string())
}

fn parse_type_expression(terms: &[Value]) -> Result<QueryExpression, String> {
    if terms.len() < 2 {
        return Err("\"type\" term requires a type string parameter".to_string());
    }
    let term = terms
        .get(1)
        .ok_or_else(|| "\"type\" term requires a type string parameter".to_string())?;
    let term = term
        .as_str()
        .ok_or_else(|| "First parameter to \"type\" term must be a type string".to_string())?;
    let file_type = match term {
        "b" => FileTypeTerm::Block,
        "c" => FileTypeTerm::Char,
        "d" => FileTypeTerm::Directory,
        "f" => FileTypeTerm::File,
        "l" => FileTypeTerm::Symlink,
        "p" => FileTypeTerm::Fifo,
        "s" => FileTypeTerm::Socket,
        "D" => FileTypeTerm::Door,
        _ => return Err(format!("invalid type string '{}'", term)),
    };
    Ok(QueryExpression::Type(file_type))
}

fn parse_size_expression(terms: &[Value]) -> Result<QueryExpression, String> {
    let relop = terms
        .get(1)
        .zip(terms.get(2))
        .map(|(op, value)| parse_relop_terms(op, value))
        .transpose()?
        .ok_or_else(|| "invalid expression".to_string())?;
    Ok(QueryExpression::Size(relop))
}

fn parse_relop_terms(op: &Value, value: &Value) -> Result<RelOp, String> {
    let op = op
        .as_str()
        .ok_or_else(|| "invalid expression".to_string())?;
    let value = value
        .as_u64()
        .ok_or_else(|| "invalid expression".to_string())?;
    Ok(match op {
        "eq" => RelOp::Eq(value),
        "ne" => RelOp::Ne(value),
        "gt" => RelOp::Gt(value),
        "ge" => RelOp::Ge(value),
        "lt" => RelOp::Lt(value),
        "le" => RelOp::Le(value),
        _ => return Err("invalid expression".to_string()),
    })
}

fn parse_since_expression(terms: &[Value]) -> Result<QueryExpression, String> {
    let value = terms
        .get(1)
        .ok_or_else(|| "invalid expression".to_string())?;
    let value = if let Some(clock) = value.as_str() {
        if matches!(parse_clock(clock), Some(ParsedClock::NamedCursor(_))) {
            return Err("named cursors are not supported in since expressions".to_string());
        }
        QuerySince::Clock(clock.to_string())
    } else if let Some(timestamp) = value.as_i64() {
        QuerySince::Timestamp(timestamp)
    } else {
        return Err("invalid expression".to_string());
    };
    let field = match terms.get(2).and_then(Value::as_str) {
        None | Some("oclock") => SinceField::ObservedClock,
        Some("cclock") => SinceField::CreatedClock,
        Some("mtime") => SinceField::ModifiedTime,
        Some("ctime") => SinceField::ChangedTime,
        Some(_) => return Err("invalid expression".to_string()),
    };
    if matches!(field, SinceField::ModifiedTime | SinceField::ChangedTime)
        && !matches!(value, QuerySince::Timestamp(_))
    {
        let field_name = match field {
            SinceField::ModifiedTime => "mtime",
            SinceField::ChangedTime => "ctime",
            _ => unreachable!(),
        };
        return Err(format!(
            "field \"{}\" requires a timestamp value for comparison in \"since\" term",
            field_name
        ));
    }
    Ok(QueryExpression::Since { value, field })
}

fn render_files(
    snapshot: &QuerySnapshot,
    query: &ParsedQuery,
    scm_changed_files: Option<&BTreeSet<PathBuf>>,
    scm_always_include_directories_supported: bool,
) -> Vec<Value> {
    let relative_root = query.relative_root.as_deref();
    let mut runtime = QueryRuntime::new(snapshot);
    let mut rendered = Vec::new();
    let scm_changed_files = scm_changed_files.map(|paths| {
        effective_scm_changed_files(paths, query, scm_always_include_directories_supported)
    });
    let candidates = if scm_changed_files.is_some() {
        (0..snapshot.files.len()).collect()
    } else {
        candidate_indexes(snapshot, query, relative_root)
    };
    let mut rendered_scm_files = BTreeSet::new();

    for index in candidates {
        let file = &snapshot.files[index];
        if scm_changed_files.is_none() && snapshot.is_fresh_instance && !file.exists {
            continue;
        }
        let name = render_name_path(file, relative_root);
        if name.as_os_str().is_empty() {
            continue;
        }
        if !in_relative_root(file, relative_root)
            || !matches_expression(file, snapshot, query, relative_root, &mut runtime)
        {
            continue;
        }
        if let Some(scm_changed_files) = scm_changed_files.as_ref() {
            if !scm_changed_files.contains(&file.path) {
                continue;
            }
            rendered_scm_files.insert(file.path.clone());
        }
        rendered.push(render_file(
            file,
            &query.fields,
            relative_root,
            &snapshot.clock_prefix,
            query.since.as_ref(),
            snapshot,
            &mut runtime,
        ));
    }

    if let Some(scm_changed_files) = scm_changed_files.as_ref() {
        for path in scm_changed_files {
            if rendered_scm_files.contains(path) {
                continue;
            }
            let file = FileRecord {
                path: path.clone(),
                exists: false,
                created_tick: 0,
                observed_tick: snapshot
                    .current_clock
                    .rsplit(':')
                    .next()
                    .and_then(|tick| tick.parse().ok())
                    .unwrap_or(0),
                created_timestamp: 0,
                observed_timestamp: 0,
            };
            let name = render_name_path(&file, relative_root);
            if name.as_os_str().is_empty()
                || !in_relative_root(&file, relative_root)
                || !matches_expression(&file, snapshot, query, relative_root, &mut runtime)
            {
                continue;
            }
            rendered.push(render_file(
                &file,
                &query.fields,
                relative_root,
                &snapshot.clock_prefix,
                query.since.as_ref(),
                snapshot,
                &mut runtime,
            ));
        }
    }

    rendered
}

fn in_relative_root(file: &FileRecord, relative_root: Option<&Path>) -> bool {
    let Some(relative_root) = relative_root else {
        return true;
    };
    file.path.starts_with(relative_root)
}

fn candidate_indexes(
    snapshot: &QuerySnapshot,
    query: &ParsedQuery,
    relative_root: Option<&Path>,
) -> Vec<usize> {
    let mut generated = false;
    let mut candidates = Vec::new();

    if since_is_generator(snapshot, query.since.as_ref()) {
        generated = true;
        for (index, file) in snapshot.files.iter().enumerate() {
            if matches_since_boundary(file, snapshot, query.since.as_ref()) {
                candidates.push(index);
            }
        }
    }

    if let Some(paths) = query.path.as_ref() {
        generated = true;
        for path in paths {
            for (index, file) in snapshot.files.iter().enumerate() {
                let candidate_name = render_name_path(file, relative_root);
                if path_matches_for_generator(
                    snapshot.root_path.as_path(),
                    file,
                    &candidate_name,
                    path,
                ) {
                    candidates.push(index);
                }
            }
        }
    }

    if let Some(globs) = query.glob.as_ref() {
        generated = true;
        for (index, file) in snapshot.files.iter().enumerate() {
            let candidate_name = render_name_path(file, relative_root);
            let candidate = candidate_name.to_string_lossy();
            if globs.iter().any(|glob| {
                glob_matches_with_options(glob, candidate.as_ref(), query.glob_options, false)
            }) {
                candidates.push(index);
            }
        }
    }

    if let Some(suffixes) = query.suffix.as_ref() {
        generated = true;
        for (index, file) in snapshot.files.iter().enumerate() {
            let candidate_name = render_name_path(file, relative_root);
            if suffixes
                .iter()
                .any(|suffix| suffix_matches(&candidate_name, suffix))
            {
                candidates.push(index);
            }
        }
    }

    if !generated {
        return (0..snapshot.files.len()).collect();
    }

    if query.dedup_results {
        let mut dedup = HashSet::new();
        candidates
            .into_iter()
            .filter(|index| {
                let name = render_name_path(&snapshot.files[*index], relative_root);
                dedup.insert(name)
            })
            .collect()
    } else {
        candidates
    }
}

fn since_is_generator(snapshot: &QuerySnapshot, since: Option<&QuerySince>) -> bool {
    match since {
        Some(QuerySince::Timestamp(_)) => true,
        Some(QuerySince::Clock(_)) => !snapshot.is_fresh_instance,
        None => false,
    }
}

fn resolve_relative_root(snapshot: &QuerySnapshot, query: &mut ParsedQuery) -> Result<(), String> {
    let Some(relative_root) = query.relative_root.as_ref() else {
        return Ok(());
    };

    if query.glob.is_some() && !snapshot.root_path.join(relative_root).is_dir() {
        return Err(format!(
            "glob_generator could not resolve {}, check your relative_root parameter!",
            relative_root.display()
        ));
    }

    Ok(())
}

fn matches_since_boundary(
    file: &FileRecord,
    snapshot: &QuerySnapshot,
    since: Option<&QuerySince>,
) -> bool {
    let Some(since) = since else {
        return file.exists;
    };
    match since {
        QuerySince::Clock(_) => {
            if snapshot.is_fresh_instance {
                return file.exists;
            }
            let Some(tick) = snapshot.since_tick else {
                return file.exists;
            };
            file.observed_tick > tick
        }
        QuerySince::Timestamp(timestamp) => file.observed_timestamp >= *timestamp,
    }
}

fn path_matches_for_generator(
    root_path: &Path,
    file: &FileRecord,
    candidate: &Path,
    path: &ParsedPath,
) -> bool {
    if candidate == path.path {
        return file.exists
            && std::fs::symlink_metadata(root_path.join(&file.path))
                .map(|metadata| !metadata.file_type().is_dir())
                .unwrap_or(true);
    }
    path_matches(file, candidate, path)
}

fn matches_expression(
    file: &FileRecord,
    snapshot: &QuerySnapshot,
    query: &ParsedQuery,
    relative_root: Option<&Path>,
    runtime: &mut QueryRuntime<'_>,
) -> bool {
    let Some(expression) = query.expression.as_ref() else {
        return true;
    };
    evaluate_expression(expression, file, snapshot, relative_root, runtime)
}

fn evaluate_expression(
    expression: &QueryExpression,
    file: &FileRecord,
    snapshot: &QuerySnapshot,
    relative_root: Option<&Path>,
    runtime: &mut QueryRuntime<'_>,
) -> bool {
    match expression {
        QueryExpression::True => true,
        QueryExpression::False => false,
        QueryExpression::Exists => file.exists,
        QueryExpression::Name {
            paths,
            wholename,
            case_insensitive,
        } => {
            let candidate = if *wholename {
                render_name_path(file, relative_root)
            } else {
                file.path
                    .file_name()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| file.path.clone())
            };
            let candidate = normalize_name_pattern(&candidate.to_string_lossy(), *case_insensitive);
            paths.iter().any(|path| path == &candidate)
        }
        QueryExpression::Match {
            pattern,
            wholename,
            options,
        } => {
            let candidate = if *wholename {
                render_name_path(file, relative_root)
            } else {
                file.path
                    .file_name()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| file.path.clone())
            };
            let candidate = candidate.to_string_lossy().to_string();
            glob_matches_with_options(pattern, &candidate, *options, true)
        }
        QueryExpression::Pcre { regex, wholename } => {
            let candidate = if *wholename {
                render_name_path(file, relative_root)
            } else {
                file.path
                    .file_name()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| file.path.clone())
            };
            regex
                .is_match(candidate.to_string_lossy().as_bytes())
                .unwrap_or(false)
        }
        QueryExpression::DirName {
            path,
            depth,
            case_insensitive,
        } => match dirname_depth_for_candidate(
            render_name_path(file, relative_root),
            path,
            *case_insensitive,
        ) {
            Some(depth_value) => compare_relop(*depth, depth_value),
            None => false,
        },
        QueryExpression::Type(expected_type) => runtime
            .metadata_for(file)
            .is_some_and(|metadata| file_type_matches(metadata.file_type(), *expected_type)),
        QueryExpression::Size(relop) => runtime
            .metadata_for(file)
            .filter(|metadata| metadata.file_type().is_file())
            .map(|metadata| metadata.len())
            .is_some_and(|size| compare_relop(*relop, size)),
        QueryExpression::Empty => runtime.metadata_for(file).is_some_and(|metadata| {
            let file_type = metadata.file_type();
            if file_type.is_file() {
                metadata.len() == 0
            } else if file_type.is_dir() {
                std::fs::read_dir(snapshot.root_path.join(&file.path))
                    .ok()
                    .is_some_and(|mut entries| entries.next().is_none())
            } else {
                false
            }
        }),
        QueryExpression::Suffix(suffixes) => suffixes
            .iter()
            .any(|suffix| suffix_matches(&render_name_path(file, relative_root), suffix)),
        QueryExpression::Since { value, field } => match value {
            QuerySince::Clock(clock) => match parse_clock(clock) {
                Some(ParsedClock::Current { tick, .. })
                | Some(ParsedClock::Legacy { tick, .. }) => {
                    let file_tick = match field {
                        SinceField::ObservedClock => file.observed_tick,
                        SinceField::CreatedClock => file.created_tick,
                        SinceField::ModifiedTime | SinceField::ChangedTime => return false,
                    };
                    if snapshot.is_fresh_instance {
                        file.exists
                    } else {
                        file_tick > tick
                    }
                }
                Some(ParsedClock::NamedCursor(_)) | None => file.exists,
            },
            QuerySince::Timestamp(timestamp) => match field {
                SinceField::ObservedClock => file.exists && file.observed_timestamp >= *timestamp,
                SinceField::CreatedClock => file.exists && file.created_timestamp >= *timestamp,
                SinceField::ModifiedTime => runtime
                    .metadata_for(file)
                    .map(|metadata| metadata.mtime())
                    .is_some_and(|mtime| mtime >= *timestamp),
                SinceField::ChangedTime => runtime
                    .metadata_for(file)
                    .map(|metadata| metadata.ctime())
                    .is_some_and(|ctime| ctime >= *timestamp),
            },
        },
        QueryExpression::AllOf(terms) => terms
            .iter()
            .all(|term| evaluate_expression(term, file, snapshot, relative_root, runtime)),
        QueryExpression::AnyOf(terms) => terms
            .iter()
            .any(|term| evaluate_expression(term, file, snapshot, relative_root, runtime)),
        QueryExpression::Not(term) => {
            !evaluate_expression(term, file, snapshot, relative_root, runtime)
        }
    }
}

fn render_file(
    file: &FileRecord,
    requested_fields: &[String],
    relative_root: Option<&Path>,
    clock_prefix: &str,
    query_since: Option<&QuerySince>,
    snapshot: &QuerySnapshot,
    runtime: &mut QueryRuntime<'_>,
) -> Value {
    let name = render_name_path(file, relative_root);
    if requested_fields.len() == 1 && requested_fields[0] == "name" {
        return json!(name);
    }

    for _ in 0..2 {
        let mut rendered = serde_json::Map::new();
        let mut need_retry = false;
        for field in requested_fields {
            let field_value = match field.as_str() {
                "name" => Some(json!(name)),
                "exists" => Some(json!(file.exists)),
                "new" => Some(json!(render_new_field(
                    file,
                    snapshot,
                    query_since,
                    runtime
                ))),
                "size" => Some(
                    runtime
                        .metadata_for(file)
                        .map_or(Value::Null, |metadata| json!(metadata.len())),
                ),
                "mode" => Some(
                    runtime
                        .metadata_for(file)
                        .map_or(Value::Null, |metadata| json!(metadata.mode())),
                ),
                "uid" => Some(
                    runtime
                        .metadata_for(file)
                        .map_or(Value::Null, |metadata| json!(metadata.uid())),
                ),
                "gid" => Some(
                    runtime
                        .metadata_for(file)
                        .map_or(Value::Null, |metadata| json!(metadata.gid())),
                ),
                "mtime" => Some(
                    runtime
                        .metadata_for(file)
                        .map_or(Value::Null, |metadata| json!(metadata.mtime())),
                ),
                "mtime_ms" => Some(render_time_scaled(runtime.metadata_for(file), "m", 1_000)),
                "mtime_us" => Some(render_time_scaled(
                    runtime.metadata_for(file),
                    "m",
                    1_000_000,
                )),
                "mtime_ns" => Some(render_time_scaled(
                    runtime.metadata_for(file),
                    "m",
                    1_000_000_000,
                )),
                "mtime_f" => Some(render_time_float(runtime.metadata_for(file), "m")),
                "ctime" => Some(
                    runtime
                        .metadata_for(file)
                        .map_or(Value::Null, |metadata| json!(metadata.ctime())),
                ),
                "ctime_ms" => Some(render_time_scaled(runtime.metadata_for(file), "c", 1_000)),
                "ctime_us" => Some(render_time_scaled(
                    runtime.metadata_for(file),
                    "c",
                    1_000_000,
                )),
                "ctime_ns" => Some(render_time_scaled(
                    runtime.metadata_for(file),
                    "c",
                    1_000_000_000,
                )),
                "ctime_f" => Some(render_time_float(runtime.metadata_for(file), "c")),
                "atime" => Some(
                    runtime
                        .metadata_for(file)
                        .map_or(Value::Null, |metadata| json!(metadata.atime())),
                ),
                "atime_ms" => Some(render_time_scaled(runtime.metadata_for(file), "a", 1_000)),
                "atime_us" => Some(render_time_scaled(
                    runtime.metadata_for(file),
                    "a",
                    1_000_000,
                )),
                "atime_ns" => Some(render_time_scaled(
                    runtime.metadata_for(file),
                    "a",
                    1_000_000_000,
                )),
                "atime_f" => Some(render_time_float(runtime.metadata_for(file), "a")),
                "ino" => Some(
                    runtime
                        .metadata_for(file)
                        .map_or(Value::Null, |metadata| json!(metadata.ino())),
                ),
                "dev" => Some(
                    runtime
                        .metadata_for(file)
                        .map_or(Value::Null, |metadata| json!(metadata.dev())),
                ),
                "nlink" => Some(
                    runtime
                        .metadata_for(file)
                        .map_or(Value::Null, |metadata| json!(metadata.nlink())),
                ),
                "type" => Some(runtime.metadata_for(file).map_or(Value::Null, |metadata| {
                    json!(render_file_type_field(metadata.file_type()))
                })),
                "cclock" => Some(json!(format!("{}:{}", clock_prefix, file.created_tick))),
                "oclock" => Some(json!(format!("{}:{}", clock_prefix, file.observed_tick))),
                "symlink_target" => match runtime.symlink_target_for(file) {
                    LazyField::Ready(value) => Some(value),
                    LazyField::NeedData => {
                        need_retry = true;
                        None
                    }
                },
                "content.sha1hex" => match runtime.sha1hex_for(file) {
                    LazyField::Ready(value) => Some(value),
                    LazyField::NeedData => {
                        need_retry = true;
                        None
                    }
                },
                _ => None,
            };

            if let Some(value) = field_value {
                rendered.insert(field.clone(), value);
            }
        }

        if !need_retry {
            return Value::Object(rendered);
        }

        runtime.load_pending_expensive_fields();
    }

    Value::Object(serde_json::Map::new())
}

fn render_name_path(file: &FileRecord, relative_root: Option<&Path>) -> PathBuf {
    if let Some(relative_root) = relative_root {
        file.path
            .strip_prefix(relative_root)
            .map(|path| path.to_path_buf())
            .unwrap_or_else(|_| file.path.clone())
    } else {
        file.path.clone()
    }
}

fn path_matches(file: &FileRecord, candidate: &Path, path: &ParsedPath) -> bool {
    if candidate == path.path {
        return file.exists;
    }
    let Ok(suffix) = candidate.strip_prefix(&path.path) else {
        return false;
    };
    let depth = suffix.components().count();
    if path.depth < 0 {
        return true;
    }
    depth <= path.depth as usize
}

fn suffix_matches(path: &Path, suffix: &str) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .is_some_and(|value| value.eq_ignore_ascii_case(suffix))
}

fn normalize_name_pattern(value: &str, case_insensitive: bool) -> String {
    let normalized = value.replace('\\', "/");
    if case_insensitive {
        normalized.to_ascii_lowercase()
    } else {
        normalized
    }
}

fn glob_matches_with_options(
    pattern: &str,
    candidate: &str,
    options: GlobOptions,
    collapse_repeated_slashes: bool,
) -> bool {
    let normalized_pattern = if collapse_repeated_slashes {
        collapse_repeated_slashes_in_path(pattern)
    } else {
        pattern.to_string()
    };
    let normalized_candidate = if collapse_repeated_slashes {
        collapse_repeated_slashes_in_path(candidate)
    } else {
        candidate.to_string()
    };
    if !options.include_dotfiles
        && candidate_has_hidden_component(&normalized_candidate)
        && !pattern_allows_hidden_component(&normalized_pattern)
    {
        return false;
    }

    let mut regex = String::from("^");
    let bytes = normalized_pattern.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if !options.noescape => {
                if i + 1 < bytes.len() {
                    push_regex_literal(&mut regex, bytes[i + 1] as char);
                    i += 2;
                } else {
                    push_regex_literal(&mut regex, '\\');
                    i += 1;
                }
            }
            b'*' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                    if i + 2 < bytes.len() && bytes[i + 2] == b'/' {
                        regex.push_str("(?:.*/)?");
                        i += 3;
                    } else {
                        regex.push_str(".*");
                        i += 2;
                    }
                } else {
                    regex.push_str("[^/]*");
                    i += 1;
                }
            }
            b'?' => {
                regex.push_str("[^/]");
                i += 1;
            }
            byte => {
                push_regex_literal(&mut regex, byte as char);
                i += 1;
            }
        }
    }
    regex.push('$');

    let mut builder = RegexBuilder::new();
    builder.caseless(!options.case_sensitive);
    builder
        .build(&regex)
        .ok()
        .and_then(|compiled| compiled.is_match(normalized_candidate.as_bytes()).ok())
        .unwrap_or(false)
}

fn candidate_has_hidden_component(candidate: &str) -> bool {
    candidate
        .split('/')
        .any(|component| component.starts_with('.') && component != "." && component != "..")
}

fn pattern_allows_hidden_component(pattern: &str) -> bool {
    pattern
        .split('/')
        .any(|component| component.starts_with('.') && component != "." && component != "..")
}

fn collapse_repeated_slashes_in_path(value: &str) -> String {
    let mut normalized = String::with_capacity(value.len());
    let mut last_was_slash = false;
    for ch in value.chars() {
        if ch == '/' {
            if !last_was_slash {
                normalized.push(ch);
            }
            last_was_slash = true;
        } else {
            normalized.push(ch);
            last_was_slash = false;
        }
    }
    normalized
}

fn push_regex_literal(regex: &mut String, ch: char) {
    match ch {
        '.' | '*' | '?' | '+' | '(' | ')' | '|' | '^' | '$' | '{' | '}' | '[' | ']' | '\\' => {
            regex.push('\\');
            regex.push(ch);
        }
        _ => regex.push(ch),
    }
}

fn format_sha1hex_error(path: &Path, err: &std::io::Error) -> Value {
    let message = match err.kind() {
        std::io::ErrorKind::PermissionDenied => "Permission denied".to_string(),
        _ => err.to_string(),
    };
    json!({"error": format!("w_stm_open {}: {}", path.display(), message)})
}

impl PcreRegex {
    fn is_match(&self, candidate: &[u8]) -> Result<bool, pcre2::Error> {
        let mut builder = RegexBuilder::new();
        builder.caseless(self.caseless);
        let regex = builder.build(&self.pattern)?;
        regex.is_match(candidate)
    }
}

fn compare_relop(relop: RelOp, value: u64) -> bool {
    match relop {
        RelOp::Eq(expected) => value == expected,
        RelOp::Ne(expected) => value != expected,
        RelOp::Gt(expected) => value > expected,
        RelOp::Ge(expected) => value >= expected,
        RelOp::Lt(expected) => value < expected,
        RelOp::Le(expected) => value <= expected,
    }
}

struct QueryRuntime<'a> {
    snapshot: &'a QuerySnapshot,
    metadata_cache: HashMap<PathBuf, Option<std::fs::Metadata>>,
    cache_key_cache: HashMap<PathBuf, Option<ExpensiveFieldCacheKey>>,
    resolved_symlink_target: HashMap<PathBuf, Value>,
    resolved_sha1hex: HashMap<PathBuf, Value>,
    pending_symlink: HashSet<PathBuf>,
    pending_sha1: HashSet<PathBuf>,
}

impl<'a> QueryRuntime<'a> {
    fn new(snapshot: &'a QuerySnapshot) -> Self {
        Self {
            snapshot,
            metadata_cache: HashMap::new(),
            cache_key_cache: HashMap::new(),
            resolved_symlink_target: HashMap::new(),
            resolved_sha1hex: HashMap::new(),
            pending_symlink: HashSet::new(),
            pending_sha1: HashSet::new(),
        }
    }

    fn metadata_for(&mut self, file: &FileRecord) -> Option<&std::fs::Metadata> {
        if !file.exists {
            return None;
        }
        let key = file.path.clone();
        self.metadata_cache
            .entry(key)
            .or_insert_with(|| {
                std::fs::symlink_metadata(self.snapshot.root_path.join(&file.path)).ok()
            })
            .as_ref()
    }

    fn symlink_target_for(&mut self, file: &FileRecord) -> LazyField {
        if let Some(value) = self.resolved_symlink_target.get(&file.path) {
            return LazyField::Ready(value.clone());
        }
        if let Some(key) = self.cache_key_for(file) {
            if let Some(value) = self
                .snapshot
                .expensive_field_caches
                .get_symlink_target(&key)
            {
                return LazyField::Ready(value);
            }
        } else {
            self.snapshot
                .expensive_field_caches
                .record_symlink_target_miss();
        }
        self.pending_symlink.insert(file.path.clone());
        LazyField::NeedData
    }

    fn sha1hex_for(&mut self, file: &FileRecord) -> LazyField {
        if let Some(value) = self.resolved_sha1hex.get(&file.path) {
            return LazyField::Ready(value.clone());
        }
        if let Some(key) = self.cache_key_for(file) {
            if let Some(value) = self.snapshot.expensive_field_caches.get_sha1hex(&key) {
                return LazyField::Ready(value);
            }
        } else {
            self.snapshot.expensive_field_caches.record_sha1hex_miss();
        }
        self.pending_sha1.insert(file.path.clone());
        LazyField::NeedData
    }

    fn cache_key_for(&mut self, file: &FileRecord) -> Option<ExpensiveFieldCacheKey> {
        if let Some(cached) = self.cache_key_cache.get(&file.path) {
            return cached.clone();
        }
        let key = self
            .metadata_for(file)
            .map(|metadata| ExpensiveFieldCacheKey::from_metadata(file.path.clone(), metadata));
        self.cache_key_cache.insert(file.path.clone(), key.clone());
        key
    }

    fn load_pending_expensive_fields(&mut self) {
        let pending_symlink: Vec<PathBuf> = self.pending_symlink.drain().collect();
        for path in pending_symlink {
            let full = self.snapshot.root_path.join(&path);
            let cache_key = std::fs::symlink_metadata(&full)
                .ok()
                .map(|metadata| ExpensiveFieldCacheKey::from_metadata(path.clone(), &metadata));
            let value = match std::fs::symlink_metadata(&full) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    std::fs::read_link(&full).map_or(Value::Null, |target| json!(target))
                }
                Ok(_) => Value::Null,
                Err(_) => Value::Null,
            };
            self.resolved_symlink_target
                .insert(path.clone(), value.clone());
            if let Some(cache_key) = cache_key {
                self.snapshot
                    .expensive_field_caches
                    .insert_symlink_target(cache_key, value);
            }
        }

        let pending_sha1: Vec<PathBuf> = self.pending_sha1.drain().collect();
        for path in pending_sha1 {
            let full = self.snapshot.root_path.join(&path);
            let cache_key = std::fs::symlink_metadata(&full)
                .ok()
                .map(|metadata| ExpensiveFieldCacheKey::from_metadata(path.clone(), &metadata));
            let value = match std::fs::symlink_metadata(&full) {
                Ok(metadata) if metadata.file_type().is_symlink() => Value::Null,
                Ok(_) => match std::fs::read(&full) {
                    Ok(contents) => {
                        let mut hasher = Sha1::new();
                        hasher.update(contents);
                        json!(format!("{:x}", hasher.finalize()))
                    }
                    Err(err)
                        if err.kind() == std::io::ErrorKind::NotFound
                            || err.kind() == std::io::ErrorKind::IsADirectory =>
                    {
                        Value::Null
                    }
                    Err(err) => format_sha1hex_error(&full, &err),
                },
                Err(err)
                    if err.kind() == std::io::ErrorKind::NotFound
                        || err.kind() == std::io::ErrorKind::IsADirectory =>
                {
                    Value::Null
                }
                Err(err) => format_sha1hex_error(&full, &err),
            };
            self.resolved_sha1hex.insert(path.clone(), value.clone());
            if let Some(cache_key) = cache_key {
                self.snapshot
                    .expensive_field_caches
                    .insert_sha1hex(cache_key, value);
            }
        }
    }
}

enum LazyField {
    NeedData,
    Ready(Value),
}

fn render_new_field(
    file: &FileRecord,
    snapshot: &QuerySnapshot,
    since: Option<&QuerySince>,
    runtime: &mut QueryRuntime<'_>,
) -> bool {
    if snapshot.is_fresh_instance {
        return true;
    }
    match since {
        None => true,
        Some(QuerySince::Clock(_)) => snapshot
            .since_tick
            .is_none_or(|tick| file.created_tick > tick),
        Some(QuerySince::Timestamp(timestamp)) => runtime
            .metadata_for(file)
            .map(|metadata| *timestamp > metadata.ctime())
            .unwrap_or(false),
    }
}

fn query_since_clock(since: &Option<QuerySince>) -> Option<&str> {
    match since {
        Some(QuerySince::Clock(clock)) => Some(clock.as_str()),
        Some(QuerySince::Timestamp(_)) | None => None,
    }
}

fn effective_scm_changed_files(
    changed_files: &BTreeSet<PathBuf>,
    query: &ParsedQuery,
    always_include_directories_supported: bool,
) -> BTreeSet<PathBuf> {
    if !query.always_include_directories || !always_include_directories_supported {
        return changed_files.clone();
    }

    let mut expanded = changed_files.clone();
    for path in changed_files {
        for parent in path.ancestors().skip(1) {
            if parent.as_os_str().is_empty() {
                break;
            }
            expanded.insert(parent.to_path_buf());
        }
    }
    expanded
}

fn render_time_scaled(metadata: Option<&std::fs::Metadata>, kind: &str, scale: i64) -> Value {
    let Some(metadata) = metadata else {
        return Value::Null;
    };
    let (secs, nanos) = match kind {
        "m" => (metadata.mtime(), metadata.mtime_nsec()),
        "c" => (metadata.ctime(), metadata.ctime_nsec()),
        "a" => (metadata.atime(), metadata.atime_nsec()),
        _ => return Value::Null,
    };
    json!(secs.saturating_mul(scale) + nanos.saturating_mul(scale) / 1_000_000_000)
}

fn render_time_float(metadata: Option<&std::fs::Metadata>, kind: &str) -> Value {
    let Some(metadata) = metadata else {
        return Value::Null;
    };
    let (secs, nanos) = match kind {
        "m" => (metadata.mtime(), metadata.mtime_nsec()),
        "c" => (metadata.ctime(), metadata.ctime_nsec()),
        "a" => (metadata.atime(), metadata.atime_nsec()),
        _ => return Value::Null,
    };
    json!(secs as f64 + (nanos as f64 * 1e-9))
}

fn render_file_type_field(file_type: std::fs::FileType) -> &'static str {
    if file_type.is_file() {
        return "f";
    }
    if file_type.is_dir() {
        return "d";
    }
    if file_type.is_symlink() {
        return "l";
    }
    if file_type.is_block_device() {
        return "b";
    }
    if file_type.is_char_device() {
        return "c";
    }
    if file_type.is_fifo() {
        return "p";
    }
    if file_type.is_socket() {
        return "s";
    }
    "?"
}

fn dirname_depth_for_candidate(
    candidate: PathBuf,
    wanted: &Path,
    case_insensitive: bool,
) -> Option<u64> {
    let parent = candidate.parent()?;
    let candidate_parts: Vec<String> = parent
        .components()
        .map(|component| component.as_os_str().to_string_lossy().to_string())
        .collect();
    let wanted_parts: Vec<String> = wanted
        .components()
        .map(|component| component.as_os_str().to_string_lossy().to_string())
        .collect();
    if wanted_parts.len() > candidate_parts.len() {
        return None;
    }

    let starts_with = wanted_parts.iter().enumerate().all(|(index, wanted_part)| {
        let candidate_part = &candidate_parts[index];
        if case_insensitive {
            candidate_part.eq_ignore_ascii_case(wanted_part)
        } else {
            candidate_part == wanted_part
        }
    });
    if !starts_with {
        return None;
    }
    Some((candidate_parts.len() - wanted_parts.len()) as u64)
}

fn file_type_matches(file_type: std::fs::FileType, expected: FileTypeTerm) -> bool {
    match expected {
        FileTypeTerm::Directory => file_type.is_dir(),
        FileTypeTerm::File => file_type.is_file(),
        FileTypeTerm::Symlink => file_type.is_symlink(),
        FileTypeTerm::Block => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::FileTypeExt;
                file_type.is_block_device()
            }
            #[cfg(not(unix))]
            {
                false
            }
        }
        FileTypeTerm::Char => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::FileTypeExt;
                file_type.is_char_device()
            }
            #[cfg(not(unix))]
            {
                false
            }
        }
        FileTypeTerm::Fifo => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::FileTypeExt;
                file_type.is_fifo()
            }
            #[cfg(not(unix))]
            {
                false
            }
        }
        FileTypeTerm::Socket => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::FileTypeExt;
                file_type.is_socket()
            }
            #[cfg(not(unix))]
            {
                false
            }
        }
        FileTypeTerm::Door => false,
    }
}

fn query_parse_error(message: &str) -> Value {
    json!({
        "version": crate::PACKAGE_VERSION,
        "error": format!("watchman::QueryParseError: failed to parse query: {}", message),
    })
}

fn query_exec_error(message: &str) -> Value {
    json!({
        "version": crate::PACKAGE_VERSION,
        "error": format!("watchman::QueryExecError: query failed: {}", message),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

    fn temp_root(label: &str) -> PathBuf {
        let unique = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock before unix epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!("watchman-query-{label}-{nanos}-{unique}"));
        fs::create_dir_all(&path).expect("create temp root");
        path
    }

    fn sha1hex(contents: &str) -> String {
        let mut hasher = Sha1::new();
        hasher.update(contents.as_bytes());
        format!("{:x}", hasher.finalize())
    }

    fn query_field_value(response: &Value, field: &str) -> Value {
        response["files"][0][field].clone()
    }

    #[test]
    fn content_sha1hex_cache_hits_and_invalidates_on_metadata_change() {
        let root = temp_root("content-sha1hex-cache");
        let file = root.join("sample.txt");
        fs::write(&file, "one").expect("write initial file");

        let view = Arc::new(InMemoryView::new_pending(root.clone(), "test", 1));
        view.reconcile_with_disk();

        let query = json!({"fields": ["name", "content.sha1hex"]});
        let first = execute_query(Arc::clone(&view), &query, None, &[], None, false);
        assert_eq!(
            query_field_value(&first, "content.sha1hex"),
            json!(sha1hex("one"))
        );

        let caches = view.expensive_field_caches();
        assert_eq!(
            caches.sha1hex_stats(),
            crate::view::ExpensiveFieldCacheStats {
                items: 1,
                max_items: 256,
                hits: 0,
                misses: 1,
                evictions: 0,
            }
        );

        let second = execute_query(Arc::clone(&view), &query, None, &[], None, false);
        assert_eq!(
            query_field_value(&second, "content.sha1hex"),
            json!(sha1hex("one"))
        );
        assert_eq!(
            caches.sha1hex_stats(),
            crate::view::ExpensiveFieldCacheStats {
                items: 1,
                max_items: 256,
                hits: 1,
                misses: 1,
                evictions: 0,
            }
        );

        std::thread::sleep(Duration::from_millis(5));
        fs::write(&file, "two").expect("rewrite file with new contents");
        view.reconcile_with_disk();

        let third = execute_query(Arc::clone(&view), &query, None, &[], None, false);
        assert_eq!(
            query_field_value(&third, "content.sha1hex"),
            json!(sha1hex("two"))
        );

        let stats = caches.sha1hex_stats();
        assert_eq!(stats.hits, 1);
        assert_eq!(stats.misses, 2);
        assert!(stats.items >= 1);
    }

    #[test]
    fn content_sha1hex_cache_can_be_disabled_with_zero_items() {
        let root = temp_root("content-sha1hex-cache-disabled");
        let file = root.join("sample.txt");
        fs::write(&file, "one").expect("write initial file");

        let view = Arc::new(InMemoryView::new_pending_with_cache_limits(
            root.clone(),
            "test",
            1,
            0,
            0,
        ));
        view.reconcile_with_disk();

        let query = json!({"fields": ["name", "content.sha1hex"]});
        let first = execute_query(Arc::clone(&view), &query, None, &[], None, false);
        assert_eq!(
            query_field_value(&first, "content.sha1hex"),
            json!(sha1hex("one"))
        );

        let second = execute_query(Arc::clone(&view), &query, None, &[], None, false);
        assert_eq!(
            query_field_value(&second, "content.sha1hex"),
            json!(sha1hex("one"))
        );

        let stats = view.expensive_field_caches().sha1hex_stats();
        assert_eq!(stats.items, 0);
        assert_eq!(stats.max_items, 0);
        assert_eq!(stats.hits, 0);
        assert_eq!(stats.misses, 2);
        assert_eq!(stats.evictions, 0);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_target_cache_hits_and_invalidates_on_metadata_change() {
        let root = temp_root("symlink-target-cache");
        let link = root.join("current");
        symlink("target-a", &link).expect("create initial symlink");

        let view = Arc::new(InMemoryView::new_pending(root.clone(), "test", 1));
        view.reconcile_with_disk();

        let query = json!({"fields": ["name", "symlink_target"]});
        let first = execute_query(Arc::clone(&view), &query, None, &[], None, false);
        assert_eq!(
            query_field_value(&first, "symlink_target"),
            json!("target-a")
        );

        let caches = view.expensive_field_caches();
        assert_eq!(
            caches.symlink_target_stats(),
            crate::view::ExpensiveFieldCacheStats {
                items: 1,
                max_items: 256,
                hits: 0,
                misses: 1,
                evictions: 0,
            }
        );

        let second = execute_query(Arc::clone(&view), &query, None, &[], None, false);
        assert_eq!(
            query_field_value(&second, "symlink_target"),
            json!("target-a")
        );
        assert_eq!(
            caches.symlink_target_stats(),
            crate::view::ExpensiveFieldCacheStats {
                items: 1,
                max_items: 256,
                hits: 1,
                misses: 1,
                evictions: 0,
            }
        );

        std::thread::sleep(Duration::from_millis(5));
        fs::remove_file(&link).expect("remove symlink before retargeting");
        symlink("target-b", &link).expect("retarget symlink");
        view.reconcile_with_disk();

        let third = execute_query(Arc::clone(&view), &query, None, &[], None, false);
        assert_eq!(
            query_field_value(&third, "symlink_target"),
            json!("target-b")
        );

        let stats = caches.symlink_target_stats();
        assert_eq!(stats.hits, 1);
        assert_eq!(stats.misses, 2);
        assert!(stats.items >= 1);
    }
}
</file>

<file path="crates/watchman/src/protocol.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::{BTreeMap, BTreeSet};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;
use serde_json::json;

use crate::config;
use crate::debug_cmds;
use crate::delegate::CppDelegate;
use crate::logging;
use crate::persistence;
use crate::poison;
use crate::root::{RootRegistry, RootResolution};
use crate::scm::ScmQueryResult;
use crate::session::{ClientSession, SessionResponse};
use crate::signals;
use crate::subscription::{SubscriptionAction, SubscriptionPolicies};
use crate::trigger::TriggerRegistry;
use crate::view::QueryableView;
use crate::watcher::WatcherOutcome;

fn watched_root_resolution_error(request: &[serde_json::Value]) -> String {
    let path = request_path(request).unwrap_or("<unknown>");
    let missing = !Path::new(path).exists();
    let missing_detail = if missing {
        ": No such file or directory"
    } else {
        ""
    };
    format!(
        "watchman::RootResolveError: failed to resolve root: unable to resolve root {path}{missing_detail}: failed to resolve root: directory {path} is not watched"
    )
}

fn watch_path_resolution_error(path: &str, err: &std::io::Error) -> String {
    let message = err.to_string();
    if err.kind() == std::io::ErrorKind::NotFound {
        return format!(
            "watchman::RootResolveError: failed to resolve root: unable to resolve root {path}: failed to resolve root: realpath({path}) -> No such file or directory"
        );
    }
    if err.kind() == std::io::ErrorKind::PermissionDenied {
        if message.contains("illegal_fstypes")
            || message.contains("configured watchman to prevent watching path")
            || message.contains("cannot watch ")
        {
            return format!(
                "watchman::RootResolveError: failed to resolve root: unable to resolve root {path}: failed to resolve root: {message}"
            );
        }
        return format!(
            "watchman::RootResolveError: failed to resolve root: unable to resolve root {path}: failed to resolve root: opendir({path}) -> Permission denied"
        );
    }
    if err.kind() == std::io::ErrorKind::InvalidData {
        return format!(
            "watchman::RootResolveError: failed to resolve root: unable to resolve root {path}: {err}"
        );
    }
    format!(
        "watchman::RootResolveError: failed to resolve root: unable to resolve root {path}: failed to resolve root: {err}"
    )
}

fn watch_project_resolution_error(path: &str, err: &std::io::Error) -> String {
    if err.kind() == std::io::ErrorKind::NotFound {
        return format!(
            "watchman::RootResolveError: failed to resolve root: unable to resolve root {path}: failed to resolve root: realpath({path}) -> No such file or directory"
        );
    }
    let message = err.to_string();
    if message.contains("enforce_root_files is set to true") {
        let root_files_detail = message
            .split_once("root_files is defined by ")
            .map(|(_, detail)| detail)
            .map(|detail| detail.replace(".  Try pulling", ". Try pulling"))
            .unwrap_or_default();
        return format!(
            "watchman::CommandValidationError: failed to validate command: resolve_projpath:  None of the files listed in global config root_files are present in path `{path}` or any of its parent directories.  root_files is defined by {root_files_detail}"
        );
    }
    if err.kind() == std::io::ErrorKind::InvalidData {
        return format!(
            "watchman::RootResolveError: failed to resolve root: unable to resolve root {path}: {err}"
        );
    }
    format!(
        "watchman::RootResolveError: failed to resolve root: unable to resolve root {path}: failed to resolve root: {err}"
    )
}

pub const COMMAND_CLOCK: &str = "clock";
pub const COMMAND_GET_SOCKNAME: &str = "get-sockname";
pub const COMMAND_GET_PID: &str = "get-pid";
pub const COMMAND_LIST_CAPABILITIES: &str = "list-capabilities";
pub const COMMAND_FIND: &str = "find";
pub const COMMAND_GET_CONFIG: &str = "get-config";
pub const COMMAND_LOG: &str = "log";
pub const COMMAND_LOG_LEVEL: &str = "log-level";
pub const COMMAND_GLOBAL_LOG_LEVEL: &str = "global-log-level";
pub const COMMAND_GET_LOG: &str = "get-log";
pub use watchman_client::COMMAND_SHUTDOWN_SERVER;
pub const COMMAND_SUBSCRIBE: &str = "subscribe";
pub const COMMAND_UNSUBSCRIBE: &str = "unsubscribe";
pub const COMMAND_FLUSH_SUBSCRIPTIONS: &str = "flush-subscriptions";
pub const COMMAND_SINCE: &str = "since";
pub const COMMAND_STATE_ENTER: &str = "state-enter";
pub const COMMAND_STATE_LEAVE: &str = "state-leave";
pub const COMMAND_QUERY: &str = "query";
pub const COMMAND_VERSION: &str = "version";
pub const COMMAND_WATCH: &str = "watch";
pub const COMMAND_WATCH_DEL: &str = "watch-del";
pub const COMMAND_WATCH_DEL_ALL: &str = "watch-del-all";
pub const COMMAND_WATCH_LIST: &str = "watch-list";
pub const COMMAND_WATCH_PROJECT: &str = "watch-project";
pub const COMMAND_TRIGGER: &str = "trigger";
pub const COMMAND_TRIGGER_DEL: &str = "trigger-del";
pub const COMMAND_TRIGGER_LIST: &str = "trigger-list";
pub const COMMAND_DEBUG_POISON: &str = "debug-poison";
pub const COMMAND_DEBUG_ROOT_STATUS: &str = "debug-root-status";
pub const COMMAND_DEBUG_RECRAWL: &str = "debug-recrawl";
pub const COMMAND_DEBUG_SHOW_CURSORS: &str = "debug-show-cursors";
pub const COMMAND_DEBUG_AGEOUT: &str = "debug-ageout";
pub const COMMAND_DEBUG_DROP_PRIVS: &str = "debug-drop-privs";
pub const COMMAND_DEBUG_SET_PARALLEL_CRAWL: &str = "debug-set-parallel-crawl";
pub const COMMAND_DEBUG_SET_SUBSCRIPTIONS_PAUSED: &str = "debug-set-subscriptions-paused";
pub const COMMAND_DEBUG_GET_SUBSCRIPTIONS: &str = "debug-get-subscriptions";
pub const COMMAND_DEBUG_GET_ASSERTED_STATES: &str = "debug-get-asserted-states";
pub const COMMAND_DEBUG_STATUS: &str = "debug-status";
pub const COMMAND_DEBUG_WATCHER_INFO: &str = "debug-watcher-info";
pub const COMMAND_DEBUG_WATCHER_INFO_CLEAR: &str = "debug-watcher-info-clear";
pub const COMMAND_DEBUG_CONTENTHASH: &str = "debug-contenthash";
pub const COMMAND_DEBUG_SYMLINK_TARGET_CACHE: &str = "debug-symlink-target-cache";
const MAX_SYNC_TIMEOUT_MS: u64 = 24 * 60 * 60 * 1000;
const DEFAULT_SINCE_FIELDS: &[&str] = &[
    "name", "exists", "new", "size", "mode", "uid", "gid", "ino", "dev", "nlink", "cclock",
    "oclock", "ctime", "mtime",
];
const DEFAULT_LEGACY_FIND_FIELDS: &[&str] = DEFAULT_SINCE_FIELDS;

const SUPPORTED_CAPABILITIES: &[&str] = &[
    "bser-v2",
    "clock-sync-timeout",
    "cmd-clock",
    "cmd-debug-poison",
    "cmd-debug-ageout",
    "cmd-debug-contenthash",
    "cmd-debug-drop-privs",
    "cmd-debug-get-asserted-states",
    "cmd-debug-get-subscriptions",
    "cmd-debug-recrawl",
    "cmd-debug-root-status",
    "cmd-debug-set-parallel-crawl",
    "cmd-debug-set-subscriptions-paused",
    "cmd-debug-show-cursors",
    "cmd-debug-status",
    "cmd-debug-symlink-target-cache",
    "cmd-debug-watcher-info",
    "cmd-debug-watcher-info-clear",
    "cmd-find",
    "cmd-flush-subscriptions",
    "cmd-get-config",
    "cmd-get-log",
    "cmd-get-pid",
    "cmd-get-sockname",
    "cmd-global-log-level",
    "cmd-list-capabilities",
    "cmd-log",
    "cmd-log-level",
    "cmd-query",
    "cmd-shutdown-server",
    "cmd-since",
    "cmd-state-enter",
    "cmd-state-leave",
    "cmd-subscribe",
    "cmd-trigger",
    "cmd-trigger-del",
    "cmd-trigger-list",
    "cmd-unsubscribe",
    "cmd-version",
    "cmd-watch",
    "cmd-watch-del",
    "cmd-watch-del-all",
    "cmd-watch-list",
    "cmd-watch-project",
    "dedup_results",
    "field-cclock",
    "field-content.sha1hex",
    "field-atime",
    "field-atime_f",
    "field-atime_ms",
    "field-atime_ns",
    "field-atime_us",
    "field-ctime",
    "field-ctime_f",
    "field-ctime_ms",
    "field-ctime_ns",
    "field-ctime_us",
    "field-dev",
    "field-exists",
    "field-gid",
    "field-ino",
    "field-mode",
    "field-mtime",
    "field-mtime_f",
    "field-mtime_ms",
    "field-mtime_ns",
    "field-mtime_us",
    "field-name",
    "field-new",
    "field-nlink",
    "field-oclock",
    "field-size",
    "field-symlink_target",
    "field-type",
    "field-uid",
    "glob_generator",
    "relative_root",
    "saved-state-local",
    "scm-git",
    "scm-hg",
    "scm-since",
    "suffix-set",
    "term-allof",
    "term-anyof",
    "term-dirname",
    "term-empty",
    "term-exists",
    "term-false",
    "term-idirname",
    "term-imatch",
    "term-iname",
    "term-ipcre",
    "term-match",
    "term-name",
    "term-not",
    "term-pcre",
    "term-since",
    "term-size",
    "term-suffix",
    "term-true",
    "term-type",
    "wildmatch",
    "wildmatch-multislash",
];

#[cfg(target_os = "macos")]
const EXTRA_CAPABILITIES: &[&str] = &[
    "cmd-debug-fsevents-inject-drop",
    "cmd-debug-kqueue-and-fsevents-recrawl",
    "watcher-eden",
    "watcher-kqueue",
    "watcher-kqueue+fsevents",
];

#[cfg(not(target_os = "macos"))]
const EXTRA_CAPABILITIES: &[&str] = &[];

#[cfg(target_os = "linux")]
const WATCHER_CAPABILITY: &str = "watcher-inotify";
#[cfg(target_os = "linux")]
const EXTRA_WATCHER_CAPABILITIES: &[&str] = &["watcher-eden"];

#[cfg(target_os = "macos")]
const WATCHER_CAPABILITY: &str = "watcher-fsevents";
#[cfg(target_os = "macos")]
const EXTRA_WATCHER_CAPABILITIES: &[&str] = &[];

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
const WATCHER_CAPABILITY: &str = "watcher-unknown";
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
const EXTRA_WATCHER_CAPABILITIES: &[&str] = &[];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Encoding {
    Json,
    BserV1,
    BserV2,
}

#[derive(Debug, Default)]
pub struct ProtocolState {
    roots: RootRegistry,
    default_session: ClientSession,
    daemon_session_roots: BTreeMap<u64, BTreeSet<String>>,
    daemon_session_subscriptions: BTreeMap<u64, crate::subscription::SubscriptionRegistry>,
    daemon_session_asserted_states: BTreeMap<u64, BTreeMap<String, BTreeSet<String>>>,
    daemon_session_unilateral: BTreeMap<u64, Vec<Value>>,
    daemon_session_overflowed: BTreeSet<u64>,
    pending_subscription_roots: BTreeSet<String>,
    triggers: TriggerRegistry,
    statefile: Option<PathBuf>,
    cpp_delegate: Option<CppDelegate>,
}

struct StateTransition<'a> {
    root_name: &'a str,
    root: &'a Path,
    clock: &'a str,
    name: &'a str,
    metadata: Option<&'a Value>,
    entering: bool,
    asserted_states: &'a BTreeSet<String>,
}

impl ProtocolState {
    pub fn with_statefile(statefile: Option<PathBuf>) -> Self {
        Self {
            statefile,
            ..Self::default()
        }
    }

    pub fn restore_from_statefile(
        statefile: Option<PathBuf>,
    ) -> std::io::Result<(Self, Vec<String>)> {
        let mut state = Self::with_statefile(statefile.clone());
        let mut warnings = Vec::new();
        if let Some(path) = statefile.as_ref() {
            let report =
                persistence::restore_statefile(path, &mut state.roots, &mut state.triggers)?;
            warnings = report.warnings;
        }
        Ok((state, warnings))
    }

    pub fn handle_request(
        &mut self,
        request: &[serde_json::Value],
        sockname: &str,
    ) -> Vec<serde_json::Value> {
        let mut session = std::mem::take(&mut self.default_session);
        let response = self
            .handle_request_for_session_impl(&mut session, request, sockname, true)
            .envelopes();
        self.prune_inactive_subscriptions(&mut session);
        self.default_session = session;
        response
    }

    pub fn handle_request_for_session(
        &mut self,
        session: &mut ClientSession,
        request: &[serde_json::Value],
        sockname: &str,
    ) -> SessionResponse {
        self.handle_request_for_session_impl(session, request, sockname, false)
    }

    fn handle_request_for_session_impl(
        &mut self,
        session: &mut ClientSession,
        request: &[serde_json::Value],
        sockname: &str,
        client_mode: bool,
    ) -> SessionResponse {
        let cmd = match validate_request_slice(request) {
            Ok(cmd) => cmd,
            Err(err) => return SessionResponse::immediate(vec![err]),
        };

        if cmd == COMMAND_DEBUG_POISON {
            return SessionResponse::immediate(vec![self.handle_debug_poison(request)]);
        }

        if let Some(reason) = poison::poisoned_reason() {
            if !matches!(
                cmd,
                COMMAND_GET_SOCKNAME
                    | COMMAND_GET_PID
                    | COMMAND_LIST_CAPABILITIES
                    | COMMAND_SHUTDOWN_SERVER
            ) {
                return SessionResponse::immediate(vec![command_error(&reason)]);
            }
        }

        if cmd == COMMAND_GET_SOCKNAME {
            return SessionResponse::immediate(vec![get_sockname_response(sockname)]);
        }
        if cmd == COMMAND_GET_PID {
            return SessionResponse::immediate(vec![
                json!({"version":crate::PACKAGE_VERSION, "pid": std::process::id()}),
            ]);
        }
        if cmd == COMMAND_GET_LOG {
            return SessionResponse::immediate(vec![self.handle_get_log(request)]);
        }
        if cmd == COMMAND_LIST_CAPABILITIES {
            return SessionResponse::immediate(vec![
                json!({"version":crate::PACKAGE_VERSION, "capabilities": capability_list()}),
            ]);
        }
        if cmd == COMMAND_VERSION {
            return SessionResponse::immediate(vec![version_response(request)]);
        }
        if cmd == COMMAND_SHUTDOWN_SERVER {
            if !session.is_owner() {
                return SessionResponse::immediate(vec![command_error(
                    "you must be the process owner to execute 'shutdown-server'",
                )]);
            }
            signals::request_shutdown();
            return SessionResponse::immediate(vec![json!({
                "version":crate::PACKAGE_VERSION,
                "shutdown-server": true
            })]);
        }
        if cmd == COMMAND_WATCH {
            return SessionResponse::immediate(vec![self.handle_watch(session, request)]);
        }
        if cmd == COMMAND_WATCH_PROJECT {
            return SessionResponse::immediate(vec![self.handle_watch_project(session, request)]);
        }
        if cmd == COMMAND_WATCH_LIST {
            return SessionResponse::immediate(vec![
                json!({"version":crate::PACKAGE_VERSION, "roots": self.roots.list_roots()}),
            ]);
        }
        if cmd == COMMAND_CLOCK {
            return SessionResponse::immediate(vec![self.handle_clock(request)]);
        }
        if cmd == COMMAND_FIND {
            return SessionResponse::immediate(vec![self.handle_find(request, client_mode)]);
        }
        if cmd == COMMAND_GET_CONFIG {
            return SessionResponse::immediate(vec![self.handle_get_config(request)]);
        }
        if cmd == COMMAND_QUERY {
            if request.get(2).is_some_and(query_requests_scm) {
                return SessionResponse::immediate(vec![self.handle_scm_query(request)]);
            }
            return SessionResponse::immediate(vec![self.handle_query(request)]);
        }
        if cmd == COMMAND_SINCE {
            return SessionResponse::immediate(vec![self.handle_since(request)]);
        }
        if cmd == COMMAND_WATCH_DEL {
            return SessionResponse::immediate(vec![self.handle_watch_del(session, request)]);
        }
        if cmd == COMMAND_WATCH_DEL_ALL {
            if !session.is_owner() {
                return SessionResponse::immediate(vec![command_error(
                    "you must be the process owner to execute 'watch-del-all'",
                )]);
            }
            let roots = self.roots.remove_all();
            self.triggers.remove_roots(roots.iter().cloned());
            for root in &roots {
                self.purge_root_subscriptions(root);
            }
            if let Err(err) = self.persist_state() {
                return SessionResponse::immediate(vec![command_error(&format!(
                    "failed to persist statefile: {err}"
                ))]);
            }
            if let Err(err) = self.sync_cpp_delegate() {
                return SessionResponse::immediate(vec![command_error(&format!(
                    "failed to sync delegated C++ daemon: {err}"
                ))]);
            }
            return SessionResponse::immediate(vec![
                json!({"version":crate::PACKAGE_VERSION, "roots": roots}),
            ]);
        }
        if cmd == COMMAND_SUBSCRIBE {
            let Some(root) = self.resolve_root(request) else {
                return SessionResponse::immediate(vec![command_error(
                    &watched_root_resolution_error(request),
                )]);
            };
            if request.get(3).is_some_and(query_requests_scm) {
                return self.handle_scm_subscribe_for_session(session, request, root);
            }
            let sub = request
                .get(2)
                .and_then(|v| v.as_str())
                .unwrap_or("subscription");
            // Upstream subscribe.cpp checks duplicate names in the client-local
            // subscription map before root association, so uniqueness is scoped
            // to a single client session (across all watched roots), not per
            // root and not daemon-wide.
            if session.has_seen_subscription(sub) {
                return SessionResponse::immediate(vec![duplicate_subscription_response(
                    &root.root,
                    sub,
                    json!(root.root.current_clock_string()),
                    root.root.asserted_states().into_iter().collect(),
                    true,
                )]);
            }
            let query = request.get(3).cloned().unwrap_or_else(|| json!({}));
            let query = inject_relative_root(&query, root.relative_path.as_deref());
            session.remember_subscription(sub);
            let (defer, drop, defer_vcs) = subscribe_policies(request.get(3));
            let _ = session.subscriptions_mut().register(
                sub,
                root.root.canonical_path().display().to_string(),
                query.clone(),
                json!(root.root.current_clock_string()),
                SubscriptionPolicies {
                    defer,
                    drop,
                    defer_vcs,
                },
            );
            let initial =
                crate::query::execute_query(root.root.view(), &query, None, &[], None, false);
            let immediate = vec![
                subscribe_response(
                    sub,
                    json!(root.root.current_clock_string()),
                    root.root.asserted_states().into_iter().collect(),
                    None,
                ),
                unilateral_response(
                    sub,
                    root.root.canonical_path(),
                    root.root.is_fresh_instance(),
                    json!(root.root.current_clock_string()),
                    None,
                    None,
                    initial["files"].clone(),
                ),
            ];
            return SessionResponse::immediate(immediate);
        }
        if cmd == COMMAND_UNSUBSCRIBE {
            let sub = request.get(2).and_then(|v| v.as_str()).unwrap_or_default();
            session.subscriptions_mut().unsubscribe(sub);
            session.forget_subscription(sub);
            return SessionResponse::immediate(vec![
                json!({"version":crate::PACKAGE_VERSION,"unsubscribe":sub}),
            ]);
        }
        if cmd == COMMAND_FLUSH_SUBSCRIPTIONS {
            if request.len() != 3 {
                return SessionResponse::immediate(vec![command_error(
                    "wrong number of arguments to 'flush-subscriptions'",
                )]);
            }
            let Some(root) = self.resolve_root(request) else {
                return SessionResponse::immediate(vec![command_error(
                    &watched_root_resolution_error(request),
                )]);
            };
            let sync_timeout = match parse_flush_subscriptions_sync_timeout(request.get(2)) {
                Ok(sync_timeout) => sync_timeout,
                Err(err) => return SessionResponse::immediate(vec![command_error(&err)]),
            };
            let selected = request
                .get(2)
                .and_then(|value| value.get("subscriptions"))
                .map(parse_subscription_selection)
                .transpose();
            let selected = match selected {
                Ok(selected) => selected,
                Err(err) => return SessionResponse::immediate(vec![command_error(&err)]),
            };
            if let Some(selected) = selected.as_ref() {
                for name in selected {
                    let Some(entry) = session.subscriptions().subscriptions.get(name) else {
                        return SessionResponse::immediate(vec![command_error(&format!(
                            "this client does not have a subscription named '{}'",
                            name
                        ))]);
                    };
                    if entry.root != root.root.canonical_path().display().to_string() {
                        return SessionResponse::immediate(vec![command_error(&format!(
                            "subscription '{}' is on root '{}' different from command root '{}'",
                            name,
                            entry.root,
                            root.root.canonical_path().display(),
                        ))]);
                    }
                }
            }
            let _ = root.root.poll_settle_ready(Duration::from_millis(25));
            if let Some(timeout_ms) = sync_timeout.filter(|timeout| *timeout > 0) {
                if let Err(err) = root.root.sync_to_now(Duration::from_millis(timeout_ms)) {
                    return SessionResponse::immediate(vec![command_error(&err.to_string())]);
                }
            }
            let response =
                self.handle_flush_subscriptions_for_session(session, &root, selected.as_ref());
            return SessionResponse::immediate(response);
        }
        if cmd == COMMAND_STATE_ENTER || cmd == COMMAND_STATE_LEAVE {
            let Some(root) = self.resolve_root(request) else {
                return SessionResponse::immediate(vec![command_error(
                    &watched_root_resolution_error(request),
                )]);
            };
            let state_arg = match parse_state_argument(request, cmd) {
                Ok(state_arg) => state_arg,
                Err(err) => return SessionResponse::immediate(vec![command_error(&err)]),
            };
            let root_name = root.root.canonical_path().display().to_string();
            if cmd == COMMAND_STATE_ENTER {
                if root.root.asserted_states().contains(&state_arg.name) {
                    return SessionResponse::immediate(vec![command_error(&format!(
                        "state {} is already asserted",
                        state_arg.name
                    ))]);
                }
                if state_arg
                    .sync_timeout
                    .is_some_and(|timeout| timeout > MAX_SYNC_TIMEOUT_MS)
                {
                    return SessionResponse::immediate(vec![command_error(&format!(
                        "the sync_timeout option passed to '{}' must be <= {}",
                        cmd, MAX_SYNC_TIMEOUT_MS
                    ))]);
                }
                root.root.set_asserted_state(&state_arg.name, true);
                session.remember_asserted_state(&root_name, &state_arg.name);
                session.subscriptions_mut().recompute_policies_for_root(
                    &root_name,
                    &root.root.asserted_states(),
                    &root.root.current_clock_string(),
                );
                if let Some(timeout_ms) = state_arg.sync_timeout.filter(|timeout| *timeout > 0) {
                    if let Err(err) = root.root.sync_to_now(Duration::from_millis(timeout_ms)) {
                        return SessionResponse::immediate(vec![command_error(&err.to_string())]);
                    }
                }
                if state_arg.notify_transition {
                    self.queue_state_transition_for_daemon_sessions(StateTransition {
                        root_name: &root_name,
                        root: root.root.canonical_path(),
                        clock: &root.root.current_clock_string(),
                        name: &state_arg.name,
                        metadata: state_arg.metadata.as_ref(),
                        entering: true,
                        asserted_states: &root.root.asserted_states(),
                    });
                }
                return SessionResponse::immediate(self.state_transition_response(
                    session,
                    root.root.canonical_path(),
                    &root.root.current_clock_string(),
                    &state_arg.name,
                    state_arg.metadata.clone(),
                    state_arg.notify_transition,
                ));
            }
            if !session.owns_asserted_state(&root_name, &state_arg.name) {
                return SessionResponse::immediate(vec![command_error(&format!(
                    "state {} is not asserted",
                    state_arg.name
                ))]);
            }
            if state_arg
                .sync_timeout
                .is_some_and(|timeout| timeout > MAX_SYNC_TIMEOUT_MS)
            {
                return SessionResponse::immediate(vec![command_error(&format!(
                    "the sync_timeout option passed to '{}' must be <= {}",
                    cmd, MAX_SYNC_TIMEOUT_MS
                ))]);
            }
            root.root.set_asserted_state(&state_arg.name, false);
            session.forget_asserted_state(&root_name, &state_arg.name);
            session.subscriptions_mut().recompute_policies_for_root(
                &root_name,
                &root.root.asserted_states(),
                &root.root.current_clock_string(),
            );
            if let Some(timeout_ms) = state_arg.sync_timeout.filter(|timeout| *timeout > 0) {
                if let Err(err) = root.root.sync_to_now(Duration::from_millis(timeout_ms)) {
                    return SessionResponse::immediate(vec![command_error(&err.to_string())]);
                }
            }
            self.queue_state_transition_for_daemon_sessions(StateTransition {
                root_name: &root_name,
                root: root.root.canonical_path(),
                clock: &root.root.current_clock_string(),
                name: &state_arg.name,
                metadata: state_arg.metadata.as_ref(),
                entering: false,
                asserted_states: &root.root.asserted_states(),
            });
            return SessionResponse::immediate(self.state_transition_response(
                session,
                root.root.canonical_path(),
                &root.root.current_clock_string(),
                &state_arg.name,
                state_arg.metadata,
                false,
            ));
        }
        if cmd == COMMAND_TRIGGER {
            return SessionResponse::immediate(vec![self.handle_trigger(session, request)]);
        }
        if cmd == COMMAND_LOG_LEVEL {
            return SessionResponse::immediate(vec![
                self.handle_log_level(request, COMMAND_LOG_LEVEL),
            ]);
        }
        if cmd == COMMAND_GLOBAL_LOG_LEVEL {
            return SessionResponse::immediate(vec![
                self.handle_log_level(request, COMMAND_GLOBAL_LOG_LEVEL),
            ]);
        }
        if cmd == COMMAND_LOG {
            return SessionResponse::immediate(vec![self.handle_log(request)]);
        }
        if cmd == COMMAND_TRIGGER_DEL {
            return SessionResponse::immediate(vec![self.handle_trigger_del(request)]);
        }
        if cmd == COMMAND_TRIGGER_LIST {
            return SessionResponse::immediate(vec![self.handle_trigger_list(request)]);
        }
        if cmd == COMMAND_DEBUG_ROOT_STATUS {
            return SessionResponse::immediate(vec![self.handle_debug_root_status(request)]);
        }
        if cmd == COMMAND_DEBUG_RECRAWL {
            return SessionResponse::immediate(vec![self.handle_debug_recrawl(session, request)]);
        }
        if cmd == COMMAND_DEBUG_SHOW_CURSORS {
            return SessionResponse::immediate(vec![self.handle_debug_show_cursors(request)]);
        }
        if cmd == COMMAND_DEBUG_AGEOUT {
            return SessionResponse::immediate(vec![self.handle_debug_ageout(request)]);
        }
        if cmd == COMMAND_DEBUG_DROP_PRIVS {
            return SessionResponse::immediate(vec![
                self.handle_debug_drop_privs(session, request),
            ]);
        }
        if cmd == COMMAND_DEBUG_SET_PARALLEL_CRAWL {
            return SessionResponse::immediate(vec![self.handle_debug_set_parallel_crawl(request)]);
        }
        if cmd == COMMAND_DEBUG_SET_SUBSCRIPTIONS_PAUSED {
            return SessionResponse::immediate(vec![
                self.handle_debug_set_subscriptions_paused(session, request),
            ]);
        }
        if cmd == COMMAND_DEBUG_GET_SUBSCRIPTIONS {
            return SessionResponse::immediate(vec![
                self.handle_debug_get_subscriptions(session, request),
            ]);
        }
        if cmd == COMMAND_DEBUG_GET_ASSERTED_STATES {
            return SessionResponse::immediate(vec![
                self.handle_debug_get_asserted_states(request),
            ]);
        }
        if cmd == COMMAND_DEBUG_STATUS {
            return SessionResponse::immediate(vec![self.handle_debug_status(session, request)]);
        }
        if cmd == COMMAND_DEBUG_WATCHER_INFO {
            return SessionResponse::immediate(vec![self.handle_debug_watcher_info(request)]);
        }
        if cmd == COMMAND_DEBUG_WATCHER_INFO_CLEAR {
            return SessionResponse::immediate(vec![self.handle_debug_watcher_info_clear(request)]);
        }
        if cmd == COMMAND_DEBUG_CONTENTHASH || cmd == COMMAND_DEBUG_SYMLINK_TARGET_CACHE {
            return SessionResponse::immediate(vec![self.handle_debug_cache_stats(request, cmd)]);
        }

        SessionResponse::immediate(vec![unknown_command(cmd)])
    }

    fn handle_watch(
        &mut self,
        session: &ClientSession,
        request: &[serde_json::Value],
    ) -> serde_json::Value {
        let path = match request_root_path(request) {
            Ok(path) => path,
            Err(err) => return command_error(err),
        };

        if !session.is_owner() && self.roots.resolve_existing(path).ok().flatten().is_none() {
            return command_error("you must be the process owner to execute 'watch'");
        }

        match self.roots.watch_path(path) {
            Ok(root) => {
                if let Err(err) = root.prepare_for_use() {
                    return command_error(&format!("failed to attach watcher backend: {err}"));
                }
                if let Err(err) = self.persist_state() {
                    return command_error(&format!("failed to persist statefile: {err}"));
                }
                if let Err(err) = self.sync_cpp_delegate() {
                    return command_error(&format!("failed to sync delegated C++ daemon: {err}"));
                }
                let mut response = json!({
                    "version": crate::PACKAGE_VERSION,
                    "watch": root.canonical_path(),
                    "watcher": root.watcher(),
                });
                attach_root_warning(&mut response, root.warning());
                response
            }
            Err(err) => command_error(&watch_path_resolution_error(path, &err)),
        }
    }

    fn handle_watch_project(
        &mut self,
        session: &ClientSession,
        request: &[serde_json::Value],
    ) -> serde_json::Value {
        let path = match request_root_path(request) {
            Ok(path) => path,
            Err(err) => return command_error(err),
        };

        if !session.is_owner() && self.roots.resolve_existing(path).ok().flatten().is_none() {
            return command_error("you must be the process owner to execute 'watch-project'");
        }

        match self.roots.watch_project_path(path) {
            Ok(resolution) => {
                if let Err(err) = resolution.root.prepare_for_use() {
                    return command_error(&format!("failed to attach watcher backend: {err}"));
                }
                if let Err(err) = self.persist_state() {
                    return command_error(&format!("failed to persist statefile: {err}"));
                }
                if let Err(err) = self.sync_cpp_delegate() {
                    return command_error(&format!("failed to sync delegated C++ daemon: {err}"));
                }
                let mut response = serde_json::Map::new();
                response.insert("version".to_string(), json!(crate::PACKAGE_VERSION));
                response.insert("watch".to_string(), json!(resolution.root.canonical_path()));
                response.insert("watcher".to_string(), json!(resolution.root.watcher()));
                if let Some(relative_path) = resolution.relative_path {
                    response.insert("relative_path".to_string(), json!(relative_path));
                }
                let mut response = serde_json::Value::Object(response);
                attach_root_warning(&mut response, resolution.root.warning());
                response
            }
            Err(err) => command_error(&watch_project_resolution_error(path, &err)),
        }
    }

    fn handle_clock(&mut self, request: &[serde_json::Value]) -> serde_json::Value {
        if !(request.len() == 2 || request.len() == 3) {
            return command_error("wrong number of arguments to 'clock'");
        }

        if let Some(opts) = request.get(2) {
            if !opts.is_object() {
                return command_error("the third argument to 'clock' must be an optional object");
            }
        }

        let sync_timeout = match parse_sync_timeout_option(request.get(2), "clock") {
            Ok(sync_timeout) => sync_timeout,
            Err(err) => return command_error(&err),
        };

        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };

        if let Err(err) = self.sync_root_for_request(&root.root) {
            return command_error(&err);
        }
        let clock = if let Some(timeout_ms) = sync_timeout.filter(|timeout| *timeout > 0) {
            if let Err(err) = root.root.sync_to_now(Duration::from_millis(timeout_ms)) {
                return command_error(&err.to_string());
            }
            root.root.view().sync_clock_string()
        } else {
            root.root.current_clock_string()
        };

        json!({"version":crate::PACKAGE_VERSION, "clock": clock})
    }

    fn handle_find(
        &mut self,
        request: &[serde_json::Value],
        client_mode: bool,
    ) -> serde_json::Value {
        if request.len() < 2 {
            return command_error("not enough arguments for 'find'");
        }

        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        if let Err(err) = self.sync_root_for_request(&root.root) {
            return command_error(&err);
        }

        let query = match build_legacy_find_query(request, 2, client_mode) {
            Ok(query) => inject_relative_root(&query, root.relative_path.as_deref()),
            Err(err) => return query_parse_error(&err),
        };
        let sync_timeout = match crate::query::parse_query_sync_timeout(&query) {
            Ok(sync_timeout) => sync_timeout,
            Err(error) => return query_parse_error(&error),
        };

        let mut cookie_files = Vec::new();
        let should_sync = sync_timeout.unwrap_or(60_000);
        if should_sync > 0 {
            let sync = match root.root.sync_to_now(Duration::from_millis(should_sync)) {
                Ok(sync) => sync,
                Err(err) => return command_error(&err.to_string()),
            };
            cookie_files = sync.cookie_file_names;
            self.pending_subscription_roots
                .insert(root.root.canonical_path().display().to_string());
            self.queue_live_subscription_updates_for_root(&root.root);
        }

        let mut response =
            crate::query::execute_query(root.root.view(), &query, None, &cookie_files, None, false);
        if response.get("error").is_some() {
            return response;
        }
        attach_root_warning(&mut response, root.root.warning());
        let mut response = json!({
            "version": crate::PACKAGE_VERSION,
            "clock": response["clock"].clone(),
            "files": response["files"].clone(),
        });
        attach_root_warning(&mut response, root.root.warning());
        response
    }

    fn handle_watch_del(
        &mut self,
        session: &ClientSession,
        request: &[serde_json::Value],
    ) -> serde_json::Value {
        let path = match request_root_path(request) {
            Ok(path) => path,
            Err(err) => return command_error(err),
        };

        if !session.is_owner() {
            return command_error("you must be the process owner to execute 'watch-del'");
        }

        match self.roots.resolve_existing(path) {
            Ok(None) => command_error(&watched_root_resolution_error(request)),
            Ok(Some(_)) => match self.roots.remove(path) {
                Ok(Some(root)) => {
                    self.triggers.remove_root(root.canonical_path());
                    self.purge_root_subscriptions(root.canonical_path());
                    if let Err(err) = self.persist_state() {
                        return command_error(&format!("failed to persist statefile: {err}"));
                    }
                    if let Err(err) = self.sync_cpp_delegate() {
                        return command_error(&format!(
                            "failed to sync delegated C++ daemon: {err}"
                        ));
                    }
                    json!({
                        "version": crate::PACKAGE_VERSION,
                        "watch-del": true,
                        "root": root.canonical_path(),
                    })
                }
                Ok(None) => command_error(&watched_root_resolution_error(request)),
                Err(err) => command_error(&format!("failed to resolve watch path: {err}")),
            },
            Err(err) => command_error(&format!("failed to resolve watch path: {err}")),
        }
    }

    fn handle_query(&mut self, request: &[serde_json::Value]) -> serde_json::Value {
        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        if let Err(err) = self.sync_root_for_request(&root.root) {
            return command_error(&err);
        }

        let Some(query) = request.get(2) else {
            return command_error("expected query object as third argument");
        };

        let query = inject_relative_root(query, root.relative_path.as_deref());
        let sync_timeout = match crate::query::parse_query_sync_timeout(&query) {
            Ok(sync_timeout) => sync_timeout,
            Err(error) => return query_parse_error(&error),
        };
        let mut cookie_files = Vec::new();
        let should_sync = sync_timeout.unwrap_or(60_000);
        if should_sync > 0 {
            let sync = match root.root.sync_to_now(Duration::from_millis(should_sync)) {
                Ok(sync) => sync,
                Err(err) => return command_error(&err.to_string()),
            };
            cookie_files = sync.cookie_file_names;
            self.pending_subscription_roots
                .insert(root.root.canonical_path().display().to_string());
            self.queue_live_subscription_updates_for_root(&root.root);
        }

        let mut response =
            crate::query::execute_query(root.root.view(), &query, None, &cookie_files, None, false);
        attach_root_warning(&mut response, root.root.warning());
        response
    }

    fn handle_since(&mut self, request: &[serde_json::Value]) -> serde_json::Value {
        if request.len() < 3 {
            return command_error("not enough arguments for 'since'");
        }

        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        if let Err(err) = self.sync_root_for_request(&root.root) {
            return command_error(&err);
        }
        let Some(clockspec) = request.get(2).and_then(Value::as_str) else {
            return command_error("expected argument 2 to be a valid clockspec");
        };

        let mut query = match build_legacy_find_query(request, 3, false) {
            Ok(query) => query
                .as_object()
                .cloned()
                .expect("legacy find query should be an object"),
            Err(err) => return query_parse_error(&err),
        };
        query.insert("fields".to_string(), json!(DEFAULT_SINCE_FIELDS));
        query.insert("since".to_string(), json!(clockspec));

        let query = inject_relative_root(&Value::Object(query), root.relative_path.as_deref());
        let sync = match root.root.sync_to_now(Duration::from_millis(60_000)) {
            Ok(sync) => sync,
            Err(err) => return command_error(&err.to_string()),
        };
        let mut response = crate::query::execute_query(
            root.root.view(),
            &query,
            None,
            &sync.cookie_file_names,
            None,
            false,
        );
        attach_root_warning(&mut response, root.root.warning());
        response
    }

    fn handle_scm_query(&mut self, request: &[serde_json::Value]) -> serde_json::Value {
        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        if let Err(err) = self.sync_root_for_request(&root.root) {
            return command_error(&err);
        }
        let Some(query) = request.get(2) else {
            return command_error("expected query object as third argument");
        };
        let scm_since_has_prior_clock = query
            .as_object()
            .and_then(|query| query.get("since"))
            .and_then(Value::as_object)
            .and_then(|since| since.get("clock"))
            .and_then(Value::as_str)
            .is_some();
        let query = inject_relative_root(query, root.relative_path.as_deref());
        let scm = match resolve_scm_query(
            root.root.canonical_path(),
            &query,
            &root.root.current_clock_string(),
        ) {
            Ok(scm) => scm,
            Err(err) => return command_error(&err),
        };

        let mut effective_query = query.clone();
        if let Some(clock) = scm.since_clock_override.as_ref() {
            if let Some(query_object) = effective_query.as_object_mut() {
                query_object.insert("since".to_string(), json!(clock));
            }
        }

        let mut response = crate::query::execute_query(
            root.root.view(),
            &effective_query,
            scm.saved_state_info.clone(),
            &[],
            scm.changed_files.as_ref(),
            scm.always_include_directories_supported,
        );
        if scm_since_has_prior_clock {
            response["is_fresh_instance"] = json!(false);
        }
        response["clock"] = scm.clock;
        if let Some(saved_state_info) = scm.saved_state_info {
            response["saved-state-info"] = saved_state_info;
        }
        attach_root_warning(&mut response, root.root.warning());
        response
    }

    fn handle_get_config(&self, request: &[serde_json::Value]) -> serde_json::Value {
        if request.len() != 2 {
            return command_error("wrong number of arguments for 'get-config'");
        }

        let path = match request_root_path(request) {
            Ok(path) => path,
            Err(err) => return command_error(err),
        };
        let config = match self.roots.resolve_existing(path) {
            Ok(Some(root)) => root.root.local_config_object().unwrap_or_else(|| json!({})),
            Ok(None) => match config::Configuration::for_root(std::path::Path::new(path)) {
                Ok(config) => config.local_object().unwrap_or_else(|| json!({})),
                Err(err) => return command_error(&format!("failed to load config: {err}")),
            },
            Err(err) => return command_error(&format!("failed to load config: {err}")),
        };
        json!({
            "version": crate::PACKAGE_VERSION,
            "config": config,
        })
    }

    fn handle_flush_subscriptions_for_session(
        &self,
        session: &mut ClientSession,
        root: &RootResolution,
        selected: Option<&BTreeSet<String>>,
    ) -> Vec<serde_json::Value> {
        let root_name = root.root.canonical_path().display().to_string();
        let selected_names = session
            .subscriptions()
            .subscriptions
            .iter()
            .filter(|(name, entry)| {
                entry.root == root_name && selected.is_none_or(|selected| selected.contains(*name))
            })
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>();

        let mut synced = Vec::new();
        let mut no_sync_needed = Vec::new();
        let mut dropped = Vec::new();
        let mut envelopes = Vec::new();

        for name in selected_names {
            let Some(entry) = session.subscriptions().subscriptions.get(&name).cloned() else {
                continue;
            };

            if entry.dropped {
                dropped.push(name);
                continue;
            }

            let query = subscription_query_for_delivery(&entry.query, &entry.since);
            let result =
                crate::query::execute_query(root.root.view(), &query, None, &[], None, false);
            let clock = result["clock"].clone();
            let files = result["files"].clone();
            let has_files = files.as_array().is_some_and(|files| !files.is_empty());
            session
                .subscriptions_mut()
                .set_since_value(&name, clock.clone());
            if let Some(entry) = session.subscriptions_mut().subscriptions.get_mut(&name) {
                entry.deferred = false;
            }

            if has_files {
                synced.push(name.clone());
                envelopes.push(unilateral_response(
                    &name,
                    root.root.canonical_path(),
                    false,
                    clock,
                    Some(entry.since.clone()),
                    None,
                    files,
                ));
            } else {
                no_sync_needed.push(name);
            }
        }

        envelopes.push(json!({
            "version": crate::PACKAGE_VERSION,
            "clock": root.root.current_clock_string(),
            "synced": synced,
            "no_sync_needed": no_sync_needed,
            "dropped": dropped,
        }));
        envelopes
    }

    fn state_transition_response(
        &self,
        session: &ClientSession,
        root: &std::path::Path,
        clock: &str,
        name: &str,
        metadata: Option<Value>,
        entering: bool,
    ) -> Vec<serde_json::Value> {
        let mut response = if entering {
            vec![json!({"version":crate::PACKAGE_VERSION,"state-enter":name})]
        } else {
            vec![json!({"version":crate::PACKAGE_VERSION,"state-leave":name})]
        };

        let root_name = root.display().to_string();
        for (sub_name, entry) in &session.subscriptions().subscriptions {
            if entry.root != root_name
                || (!entry.defer.contains(name) && !entry.drop.contains(name))
            {
                continue;
            }
            let mut pdu = json!({
                "version": crate::PACKAGE_VERSION,
                "subscription": sub_name,
                "root": root,
                "clock": clock,
                "unilateral": true,
            });
            if entering {
                pdu["state-enter"] = json!(name);
            } else {
                pdu["state-leave"] = json!(name);
            }
            if let Some(metadata) = metadata.clone() {
                pdu["metadata"] = metadata;
            }
            response.push(pdu);
        }

        response
    }

    fn queue_state_transition_for_daemon_sessions(&mut self, transition: StateTransition<'_>) {
        let mut queued = Vec::new();
        for (session_id, registry) in self.daemon_session_subscriptions.iter_mut() {
            registry.recompute_policies_for_root(
                transition.root_name,
                transition.asserted_states,
                transition.clock,
            );
            let envelopes = registry
                .subscriptions
                .iter()
                .filter(|(_, entry)| {
                    entry.root == transition.root_name
                        && (entry.defer.contains(transition.name)
                            || entry.drop.contains(transition.name))
                })
                .map(|(sub_name, _)| {
                    let mut pdu = json!({
                        "version": crate::PACKAGE_VERSION,
                        "subscription": sub_name,
                        "root": transition.root,
                        "clock": transition.clock,
                        "unilateral": true,
                    });
                    if transition.entering {
                        pdu["state-enter"] = json!(transition.name);
                    } else {
                        pdu["state-leave"] = json!(transition.name);
                    }
                    if let Some(metadata) = transition.metadata {
                        pdu["metadata"] = metadata.clone();
                    }
                    pdu
                })
                .take(crate::session::MAX_PENDING_UNILATERAL + 1)
                .collect::<Vec<_>>();
            if !envelopes.is_empty() {
                queued.push((*session_id, envelopes));
            }
        }
        for (session_id, envelopes) in queued {
            self.queue_daemon_session_unilateral(session_id, envelopes);
        }
    }

    fn queue_daemon_session_unilateral(
        &mut self,
        session_id: u64,
        envelopes: impl IntoIterator<Item = Value>,
    ) {
        if self.daemon_session_overflowed.contains(&session_id) {
            return;
        }

        let pending = self
            .daemon_session_unilateral
            .get(&session_id)
            .map_or(0, Vec::len);
        let capacity = crate::session::MAX_PENDING_UNILATERAL.saturating_sub(pending);
        let mut envelopes = envelopes.into_iter();
        let mut accepted = Vec::with_capacity(capacity.saturating_add(1));
        while accepted.len() <= capacity {
            let Some(envelope) = envelopes.next() else {
                break;
            };
            accepted.push(envelope);
        }

        if accepted.len() > capacity {
            self.clear_daemon_session_subscriptions(session_id);
            self.daemon_session_overflowed.insert(session_id);
            return;
        }

        if !accepted.is_empty() {
            self.daemon_session_unilateral
                .entry(session_id)
                .or_default()
                .extend(accepted);
        }
    }

    fn handle_scm_subscribe_for_session(
        &mut self,
        session: &mut ClientSession,
        request: &[serde_json::Value],
        root: RootResolution,
    ) -> SessionResponse {
        let Some(query) = request.get(3) else {
            return SessionResponse::immediate(vec![command_error(
                "expected query object as fourth argument",
            )]);
        };
        let query = inject_relative_root(query, root.relative_path.as_deref());
        let scm = match resolve_scm_query(
            root.root.canonical_path(),
            &query,
            &root.root.current_clock_string(),
        ) {
            Ok(scm) => scm,
            Err(err) => return SessionResponse::immediate(vec![query_error(&err)]),
        };

        let sub = request
            .get(2)
            .and_then(|v| v.as_str())
            .unwrap_or("subscription");
        if session.has_seen_subscription(sub) {
            return SessionResponse::immediate(vec![duplicate_subscription_response(
                &root.root,
                sub,
                scm.clock.clone(),
                root.root.asserted_states().into_iter().collect(),
                true,
            )]);
        }

        session.remember_subscription(sub);
        let (defer, drop, defer_vcs) = subscribe_policies(request.get(3));
        let _ = session.subscriptions_mut().register(
            sub,
            root.root.canonical_path().display().to_string(),
            query.clone(),
            scm.clock.clone(),
            SubscriptionPolicies {
                defer,
                drop,
                defer_vcs,
            },
        );
        let initial = crate::query::execute_query(
            root.root.view(),
            &query,
            scm.saved_state_info.clone(),
            &[],
            scm.changed_files.as_ref(),
            scm.always_include_directories_supported,
        );
        let initial_files = initial.get("files").cloned().unwrap_or_else(|| json!([]));
        let initial_since = scm_initial_since(&scm.clock);

        SessionResponse::immediate(vec![
            subscribe_response(
                sub,
                scm.clock.clone(),
                root.root.asserted_states().into_iter().collect(),
                scm.saved_state_info.clone(),
            ),
            unilateral_response(
                sub,
                root.root.canonical_path(),
                root.root.is_fresh_instance(),
                scm.clock,
                Some(initial_since),
                scm.saved_state_info,
                initial_files,
            ),
        ])
    }

    fn handle_trigger(
        &mut self,
        session: &ClientSession,
        request: &[serde_json::Value],
    ) -> serde_json::Value {
        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        if !session.is_owner() {
            return command_error("you must be the process owner to execute 'trigger'");
        }
        let Some(raw_trigger) = request.get(2) else {
            return command_error("not enough arguments for 'trigger'");
        };
        let trigger = if raw_trigger.is_string() {
            match build_legacy_trigger_definition(request) {
                Ok(trigger) => trigger,
                Err(err) => return command_error(&err),
            }
        } else {
            raw_trigger.clone()
        };
        match self.triggers.register(
            root.root.canonical_path(),
            trigger,
            root.root.current_clock_string(),
        ) {
            Ok((name, disposition)) => {
                if let Err(err) = self.persist_state() {
                    return command_error(&format!("failed to persist statefile: {err}"));
                }
                if let Err(err) = self.sync_cpp_delegate() {
                    return command_error(&format!("failed to sync delegated C++ daemon: {err}"));
                }
                json!({
                    "version": crate::PACKAGE_VERSION,
                    "triggerid": name,
                    "disposition": disposition.as_str(),
                })
            }
            Err(err) => command_error(&err),
        }
    }

    fn handle_trigger_del(&mut self, request: &[serde_json::Value]) -> serde_json::Value {
        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        let Some(name) = request.get(2).and_then(|value| value.as_str()) else {
            return command_error("expected 2nd parameter to be trigger name");
        };
        let deleted = self.triggers.remove(root.root.canonical_path(), name);
        if deleted {
            if let Err(err) = self.persist_state() {
                return command_error(&format!("failed to persist statefile: {err}"));
            }
            if let Err(err) = self.sync_cpp_delegate() {
                return command_error(&format!("failed to sync delegated C++ daemon: {err}"));
            }
        }
        json!({"version":crate::PACKAGE_VERSION, "deleted": deleted, "trigger": name})
    }

    fn handle_trigger_list(&mut self, request: &[serde_json::Value]) -> serde_json::Value {
        let root = match self.resolve_root(request) {
            Some(root) => root,
            None => {
                let Some(path) = request_path(request) else {
                    return command_error(&watched_root_resolution_error(request));
                };
                return command_error(&format!(
                    "watchman::RootResolveError: failed to resolve root: unable to resolve root {path}: failed to resolve root: directory {path} is not watched"
                ));
            }
        };
        json!({
            "version": crate::PACKAGE_VERSION,
            "triggers": self.triggers.list(root.root.canonical_path()),
        })
    }

    fn handle_debug_poison(&mut self, request: &[serde_json::Value]) -> serde_json::Value {
        let (path, options) = if let Some(path) = request.get(1).and_then(Value::as_str) {
            (path, request.get(2).and_then(Value::as_object))
        } else if let Some(options) = request.get(1).and_then(Value::as_object) {
            (
                options
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("<unknown>"),
                Some(options),
            )
        } else {
            return command_error(
                "second argument to 'debug-poison' must be either a path string or an object",
            );
        };
        let syscall = options
            .and_then(|opts| opts.get("syscall"))
            .and_then(Value::as_str)
            .unwrap_or("debug-poison");
        let err = options
            .and_then(|opts| opts.get("message"))
            .and_then(Value::as_str)
            .map(std::io::Error::other)
            .unwrap_or_else(|| std::io::Error::other("Cannot allocate memory"));
        poison::set_poison_state(path, std::time::SystemTime::now(), syscall, &err);
        json!({
            "version": crate::PACKAGE_VERSION,
            "poison": poison::poisoned_reason().unwrap_or_default(),
        })
    }

    fn handle_debug_root_status(&mut self, request: &[serde_json::Value]) -> serde_json::Value {
        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };

        let options = request.get(2).and_then(Value::as_object);
        if let Some(simulated_warning) = options
            .and_then(|opts| opts.get("simulate_warning"))
            .and_then(Value::as_str)
        {
            root.root.set_warning(Some(simulated_warning.to_string()));
            root.root.view().mark_recrawl_with_warning(
                "simulated warning",
                Some(simulated_warning.to_string()),
            );
        }
        if let Some(simulated_failure) = options
            .and_then(|opts| opts.get("simulate_failure"))
            .and_then(Value::as_str)
        {
            root.root
                .cancel_with_failure_reason(simulated_failure.to_string());
        }

        let recrawl_info = root.root.view().recrawl_info().map(|info| {
            json!({
                "reason": info.reason,
                "at_tick": info.at_tick,
                "warning": info.warning,
            })
        });

        json!({
            "version": crate::PACKAGE_VERSION,
            "root": root.root.canonical_path(),
            "root_status": debug_cmds::root_status(&root.root),
            "warning": root.root.warning(),
            "failure_reason": root.root.failure_reason(),
            "canceled": root.root.is_canceled(),
            "recrawl_info": recrawl_info,
        })
    }

    fn handle_debug_recrawl(
        &mut self,
        session: &mut ClientSession,
        request: &[serde_json::Value],
    ) -> serde_json::Value {
        if request.len() != 2 {
            return command_error("wrong number of arguments for 'debug-recrawl'");
        }
        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        root.root.mark_debug_recrawl();
        let root_name = root.root.canonical_path().display().to_string();
        let current_clock = root.root.current_clock_string();
        for entry in session.subscriptions_mut().subscriptions.values_mut() {
            if entry.root == root_name {
                entry.since_clock = current_clock.clone();
                entry.since = json!(current_clock.clone());
            }
        }
        for registry in self.daemon_session_subscriptions.values_mut() {
            for entry in registry.subscriptions.values_mut() {
                if entry.root == root_name {
                    entry.since_clock = current_clock.clone();
                    entry.since = json!(current_clock.clone());
                }
            }
        }
        self.pending_subscription_roots.insert(root_name);
        json!({"version":crate::PACKAGE_VERSION, "recrawl": true})
    }

    fn handle_debug_show_cursors(&mut self, request: &[serde_json::Value]) -> serde_json::Value {
        if request.len() != 2 {
            return command_error("wrong number of arguments for 'debug-show-cursors'");
        }
        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        json!({"version":crate::PACKAGE_VERSION, "cursors": root.root.view().named_cursors()})
    }

    fn handle_debug_ageout(&mut self, request: &[serde_json::Value]) -> serde_json::Value {
        if request.len() != 3 {
            return command_error("wrong number of arguments for 'debug-ageout'");
        }
        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        let Some(min_age) = request.get(2).and_then(Value::as_i64) else {
            return command_error("third argument to 'debug-ageout' must be an integer");
        };
        root.root.view().perform_age_out(min_age);
        json!({"version":crate::PACKAGE_VERSION, "ageout": true})
    }

    fn handle_debug_drop_privs(
        &self,
        session: &mut ClientSession,
        request: &[serde_json::Value],
    ) -> serde_json::Value {
        if request.len() != 1 {
            return command_error("wrong number of arguments for 'debug-drop-privs'");
        }
        if !session.is_owner() {
            return command_error("you must be the process owner to execute 'debug-drop-privs'");
        }
        json!({"version":crate::PACKAGE_VERSION, "owner": session.drop_privileges()})
    }

    fn handle_debug_set_parallel_crawl(
        &mut self,
        request: &[serde_json::Value],
    ) -> serde_json::Value {
        if request.len() != 3 {
            return command_error("wrong number of arguments for 'debug-set-parallel-crawl'");
        }
        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        let Some(enabled) = request.get(2).and_then(Value::as_bool) else {
            return command_error("third argument to 'debug-set-parallel-crawl' must be a boolean");
        };
        root.root.set_parallel_crawl(enabled);
        json!({"version":crate::PACKAGE_VERSION, "enable_parallel_crawl": root.root.parallel_crawl_enabled()})
    }

    fn handle_debug_set_subscriptions_paused(
        &self,
        session: &mut ClientSession,
        request: &[serde_json::Value],
    ) -> serde_json::Value {
        if request.len() != 2 {
            return command_error("wrong number of arguments for 'debug-set-subscriptions-paused'");
        }
        let Some(paused) = request.get(1).and_then(Value::as_object) else {
            return command_error(
                "second argument to 'debug-set-subscriptions-paused' must be an object",
            );
        };
        match session.subscriptions_mut().debug_set_paused(paused) {
            Ok(paused) => json!({"version":crate::PACKAGE_VERSION, "paused": paused}),
            Err(err) => command_error(&err),
        }
    }

    fn handle_debug_get_subscriptions(
        &mut self,
        session: &ClientSession,
        request: &[serde_json::Value],
    ) -> serde_json::Value {
        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        let root_name = root.root.canonical_path().display().to_string();
        json!({
            "version":crate::PACKAGE_VERSION,
            "root": root.root.canonical_path(),
            "subscriptions": session.subscriptions().debug_subscriptions_for_root(&root_name),
            "unilateral_info": {"queued": 0},
        })
    }

    fn handle_debug_get_asserted_states(
        &mut self,
        request: &[serde_json::Value],
    ) -> serde_json::Value {
        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        let root_name = root.root.canonical_path().display().to_string();
        let mut states = root.root.asserted_states().into_iter().collect::<Vec<_>>();
        for session_states in self.daemon_session_asserted_states.values() {
            if let Some(asserted) = session_states.get(&root_name) {
                states.extend(asserted.iter().cloned());
            }
        }
        json!({
            "version":crate::PACKAGE_VERSION,
            "root": root.root.canonical_path(),
            "states": states,
        })
    }

    fn handle_debug_status(
        &self,
        session: &ClientSession,
        request: &[serde_json::Value],
    ) -> serde_json::Value {
        if request.len() != 1 {
            return command_error("wrong number of arguments for 'debug-status'");
        }
        debug_cmds::debug_status(&self.roots, session)
    }

    fn handle_debug_watcher_info(&mut self, request: &[serde_json::Value]) -> serde_json::Value {
        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        debug_cmds::watcher_info(&root.root)
    }

    fn handle_debug_watcher_info_clear(
        &mut self,
        request: &[serde_json::Value],
    ) -> serde_json::Value {
        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        root.root.view().clear_watcher_debug_info();
        json!({"version":crate::PACKAGE_VERSION})
    }

    fn handle_debug_cache_stats(
        &mut self,
        request: &[serde_json::Value],
        command: &str,
    ) -> serde_json::Value {
        if request.len() != 2 {
            return command_error(&format!("wrong number of arguments for '{command}'"));
        }
        let Some(root) = self.resolve_root(request) else {
            return command_error(&watched_root_resolution_error(request));
        };
        debug_cmds::cache_stats_response(&root.root, command)
    }

    fn handle_log_level(&self, request: &[serde_json::Value], command: &str) -> serde_json::Value {
        if request.len() != 2 {
            return command_error(&format!("wrong number of arguments to '{command}'"));
        }
        let Some(level) = request.get(1).and_then(Value::as_str) else {
            return command_error(&format!("invalid log level for '{command}'"));
        };
        let Some(level) = logging::LogLevel::parse(level) else {
            return command_error(&format!("invalid log level for '{command}'"));
        };
        logging::set_log_level(level);
        json!({"version":crate::PACKAGE_VERSION, "log_level": level.as_str()})
    }

    fn handle_log(&self, request: &[serde_json::Value]) -> serde_json::Value {
        if request.len() != 3 {
            return command_error("wrong number of arguments to 'log'");
        }
        let Some(level) = request.get(1).and_then(Value::as_str) else {
            return command_error("invalid log level for 'log'");
        };
        let Some(level) = logging::LogLevel::parse(level) else {
            return command_error("invalid log level for 'log'");
        };
        let Some(text) = request.get(2).and_then(Value::as_str) else {
            return command_error("expected argument 2 to be a string");
        };
        if let Err(err) = logging::write_log(level, text) {
            return command_error(&format!("failed to write log: {err}"));
        }
        json!({"version":crate::PACKAGE_VERSION, "logged": true})
    }

    fn handle_get_log(&self, request: &[serde_json::Value]) -> serde_json::Value {
        if request.len() != 1 {
            return command_error("wrong number of arguments to 'get-log'");
        }
        json!({
            "version": crate::PACKAGE_VERSION,
            "log": logging::log_path()
                .map(|path| path.display().to_string())
                .unwrap_or_default(),
        })
    }

    fn resolve_root(&self, request: &[serde_json::Value]) -> Option<RootResolution> {
        let path = request_path(request)?;
        let resolved = self.roots.resolve_exact(path).ok().flatten();
        if let Some(root) = resolved.as_ref() {
            root.root.note_client_activity();
        }
        resolved
    }

    pub fn apply_subscription_action_for_test(
        &mut self,
        name: &str,
        action: SubscriptionAction,
        current_clock: &str,
    ) {
        self.default_session
            .subscriptions_mut()
            .apply_action(name, action, current_clock);
    }

    pub fn subscription_since_for_test(&self, name: &str) -> Option<String> {
        self.default_session
            .subscriptions()
            .subscriptions
            .get(name)
            .map(|entry| entry.since_clock.clone())
    }

    pub fn roots_for_test(&self) -> &RootRegistry {
        &self.roots
    }

    pub fn sync_daemon_session_subscriptions(&mut self, session_id: u64, session: &ClientSession) {
        let subscriptions = session.subscriptions().clone();
        let roots = session
            .subscriptions()
            .subscriptions
            .values()
            .map(|entry| entry.root.clone())
            .collect::<BTreeSet<_>>();
        if roots.is_empty() {
            self.daemon_session_roots.remove(&session_id);
            self.daemon_session_subscriptions.remove(&session_id);
        } else {
            self.daemon_session_roots.insert(session_id, roots);
            self.daemon_session_subscriptions
                .insert(session_id, subscriptions);
        }
    }

    pub fn sync_daemon_session_asserted_states(
        &mut self,
        session_id: u64,
        session: &ClientSession,
    ) {
        let asserted_states = session.asserted_states().clone();
        if asserted_states.is_empty() {
            self.daemon_session_asserted_states.remove(&session_id);
        } else {
            self.daemon_session_asserted_states
                .insert(session_id, asserted_states);
        }
    }

    pub fn clear_daemon_session_subscriptions(&mut self, session_id: u64) {
        self.daemon_session_overflowed.remove(&session_id);
        self.daemon_session_roots.remove(&session_id);
        self.daemon_session_subscriptions.remove(&session_id);
        self.daemon_session_unilateral.remove(&session_id);
        if let Some(asserted_states) = self.daemon_session_asserted_states.remove(&session_id) {
            for (root_name, states) in asserted_states {
                if let Ok(Some(root)) = self.roots.resolve_existing(&root_name) {
                    for state in states {
                        root.root.set_asserted_state(&state, false);
                        self.queue_state_transition_for_daemon_sessions(StateTransition {
                            root_name: &root_name,
                            root: root.root.canonical_path(),
                            clock: &root.root.current_clock_string(),
                            name: &state,
                            metadata: None,
                            entering: false,
                            asserted_states: &root.root.asserted_states(),
                        });
                    }
                }
            }
        }
    }

    pub fn reconcile_daemon_session_subscriptions(
        &mut self,
        session_id: u64,
        session: &mut ClientSession,
    ) {
        self.prune_inactive_subscriptions(session);
        self.sync_daemon_session_subscriptions(session_id, session);
        self.sync_daemon_session_asserted_states(session_id, session);
    }

    pub fn drain_daemon_session_unilateral(
        &mut self,
        session_id: u64,
        session: &mut ClientSession,
    ) -> bool {
        if self.daemon_session_overflowed.contains(&session_id) {
            return true;
        }
        if let Some(subscriptions) = self.daemon_session_subscriptions.get(&session_id).cloned() {
            session.replace_subscriptions(subscriptions);
        }
        for envelope in self
            .daemon_session_unilateral
            .remove(&session_id)
            .unwrap_or_default()
        {
            if !session.try_queue_unilateral(envelope) {
                return true;
            }
        }
        false
    }

    #[cfg(test)]
    pub fn has_daemon_subscription_root_for_test(&self, root: &std::path::Path) -> bool {
        let root = root.display().to_string();
        self.daemon_session_roots
            .values()
            .any(|roots| roots.contains(&root))
    }

    pub fn apply_watcher_outcome_for_test(
        &mut self,
        path: &std::path::Path,
        outcome: WatcherOutcome,
    ) -> bool {
        self.apply_watcher_outcome(path, outcome)
            .expect("failed to apply watcher outcome")
    }

    pub fn apply_watcher_outcome(
        &mut self,
        path: &std::path::Path,
        outcome: WatcherOutcome,
    ) -> std::io::Result<bool> {
        let Some(root) = self.roots.resolve_existing(path).ok().flatten() else {
            return Ok(false);
        };
        if !matches!(outcome, WatcherOutcome::CancelRoot) {
            self.pending_subscription_roots
                .insert(root.root.canonical_path().display().to_string());
        }
        root.root.apply_watcher_outcome(outcome.clone());
        self.triggers
            .record_watcher_outcome(root.root.canonical_path(), &outcome);
        if matches!(outcome, WatcherOutcome::CancelRoot) {
            self.triggers.remove_root(root.root.canonical_path());
            self.purge_root_subscriptions(root.root.canonical_path());
            self.persist_state()?;
            self.sync_cpp_delegate()?;
            return Ok(true);
        }
        if !root.root.has_backend() {
            if let Err(err) = self
                .triggers
                .execute_pending(root.root.canonical_path(), root.root.view())
            {
                eprintln!(
                    "trigger execution failed for {}: {err}",
                    root.root.canonical_path().display()
                );
            }
        }
        // This method is also the synchronous watcher-event seam used by
        // embedders and tests. Its event must wake live subscriptions just as
        // an outcome consumed by `poll_runtime_activity` does.
        self.queue_live_subscription_updates_for_root(&root.root);
        Ok(true)
    }

    fn queue_live_subscription_updates_for_root(&mut self, root: &crate::root::WatchedRoot) {
        let root_name = root.canonical_path().display().to_string();
        let Some(_) = self.pending_subscription_roots.take(&root_name) else {
            return;
        };

        let session_ids = self
            .daemon_session_roots
            .iter()
            .filter(|(_, roots)| roots.contains(&root_name))
            .map(|(session_id, _)| *session_id)
            .collect::<Vec<_>>();

        let mut queued = Vec::new();
        for session_id in session_ids {
            let Some(registry) = self.daemon_session_subscriptions.get_mut(&session_id) else {
                continue;
            };

            let selected_names = registry
                .subscriptions
                .iter()
                .filter(|(_, entry)| entry.root == root_name)
                .map(|(name, _)| name.clone())
                .collect::<Vec<_>>();

            let mut envelopes = Vec::new();
            for name in selected_names {
                let Some(entry) = registry.subscriptions.get(&name).cloned() else {
                    continue;
                };
                if entry.dropped || entry.deferred || entry.debug_paused {
                    continue;
                }
                if entry.defer_vcs && vcs_lock_exists(root.canonical_path()) {
                    if let Some(entry) = registry.subscriptions.get_mut(&name) {
                        entry.deferred = true;
                    }
                    continue;
                }

                let query = subscription_query_for_delivery(&entry.query, &entry.since);
                let scm = query_requests_scm(&query)
                    .then(|| {
                        resolve_scm_query(
                            root.canonical_path(),
                            &query,
                            &root.current_clock_string(),
                        )
                    })
                    .transpose();
                let scm = match scm {
                    Ok(scm) => scm,
                    Err(_) => continue,
                };
                let mut effective_query = query.clone();
                if let Some(clock) = scm
                    .as_ref()
                    .and_then(|scm| scm.since_clock_override.as_ref())
                {
                    if let Some(query_object) = effective_query.as_object_mut() {
                        query_object.insert("since".to_string(), json!(clock));
                    }
                }
                let result = crate::query::execute_query(
                    root.view(),
                    &effective_query,
                    scm.as_ref().and_then(|scm| scm.saved_state_info.clone()),
                    &[],
                    scm.as_ref().and_then(|scm| scm.changed_files.as_ref()),
                    scm.as_ref()
                        .is_some_and(|scm| scm.always_include_directories_supported),
                );
                let clock = scm
                    .as_ref()
                    .map(|scm| scm.clock.clone())
                    .unwrap_or_else(|| result["clock"].clone());
                let files = if scm.is_some() {
                    wrap_name_string_files(result["files"].clone())
                } else {
                    result["files"].clone()
                };
                let warning = root.warning().map(Value::String);
                registry.set_since_value(&name, clock.clone());

                if files.as_array().is_some_and(|files| !files.is_empty()) || warning.is_some() {
                    let mut response = unilateral_response(
                        &name,
                        root.canonical_path(),
                        false,
                        clock,
                        Some(entry.since.clone()),
                        None,
                        files,
                    );
                    if let Some(warning) = warning {
                        response["warning"] = warning;
                    }
                    envelopes.push(response);
                    if envelopes.len() > crate::session::MAX_PENDING_UNILATERAL {
                        break;
                    }
                }
            }

            if !envelopes.is_empty() {
                queued.push((session_id, envelopes));
            }
        }
        for (session_id, envelopes) in queued {
            self.queue_daemon_session_unilateral(session_id, envelopes);
        }
    }

    fn sync_root_for_request(&mut self, root: &crate::root::WatchedRoot) -> Result<(), String> {
        let outcomes = root
            .sync_from_backend()
            .map_err(|err| format!("failed to process watcher events: {err}"))?;
        let root_path = root.canonical_path();
        let root_name = root_path.display().to_string();
        let mut canceled = false;

        for outcome in outcomes {
            if !matches!(outcome, WatcherOutcome::CancelRoot) {
                self.pending_subscription_roots.insert(root_name.clone());
            }
            self.triggers.record_watcher_outcome(root_path, &outcome);
            if matches!(outcome, WatcherOutcome::CancelRoot) {
                self.triggers.remove_root(root_path);
                canceled = true;
            }
        }

        if canceled || root.is_canceled() {
            self.purge_root_subscriptions(root_path);
            self.persist_state()
                .map_err(|err| format!("failed to persist statefile after cancel: {err}"))?;
            self.sync_cpp_delegate().map_err(|err| {
                format!("failed to sync delegated C++ daemon after cancel: {err}")
            })?;
            return Ok(());
        }

        if self.triggers.has_pending(root_path) && self.triggers.has_running(root_path) {
            self.triggers
                .execute_pending(root_path, root.view())
                .map_err(|err| {
                    format!(
                        "trigger execution failed for {}: {err}",
                        root_path.display()
                    )
                })?;
        }
        self.queue_live_subscription_updates_for_root(root);

        Ok(())
    }

    fn cancel_root_daemon_subscriptions(&mut self, root: &std::path::Path) {
        let root_name = root.display().to_string();
        self.pending_subscription_roots.remove(&root_name);
        let session_ids = self
            .daemon_session_subscriptions
            .iter()
            .filter(|(_, registry)| {
                registry
                    .subscriptions
                    .values()
                    .any(|entry| entry.root == root_name)
            })
            .map(|(session_id, _)| *session_id)
            .collect::<Vec<_>>();

        for session_id in session_ids {
            let (removed, registry_empty) = {
                let Some(registry) = self.daemon_session_subscriptions.get_mut(&session_id) else {
                    continue;
                };
                let removed = registry
                    .subscriptions
                    .iter()
                    .filter(|(_, entry)| entry.root == root_name)
                    .map(|(name, _)| name.clone())
                    .collect::<Vec<_>>();
                registry
                    .subscriptions
                    .retain(|_, entry| entry.root != root_name);
                (removed, registry.subscriptions.is_empty())
            };

            if removed.is_empty() {
                continue;
            }

            self.queue_daemon_session_unilateral(
                session_id,
                removed.iter().map(|name| {
                    json!({
                        "version": crate::PACKAGE_VERSION,
                        "subscription": name,
                        "unilateral": true,
                        "canceled": true,
                    })
                }),
            );

            if registry_empty {
                self.daemon_session_subscriptions.remove(&session_id);
            }
        }
    }

    pub fn poll_runtime_activity(&mut self) -> Vec<String> {
        let mut errors = Vec::new();
        if signals::consume_reload_request() {
            if let Err(err) = config::reload_global_config() {
                errors.push(format!("failed to reload global config: {err}"));
            }
        }
        for root in self.roots.active_roots() {
            if let Err(err) = self.triggers.reap_finished(root.canonical_path()) {
                errors.push(format!(
                    "failed to reap trigger processes for {}: {err}",
                    root.canonical_path().display()
                ));
            }
            let mut canceled_during_poll = false;
            let mut saw_watcher_outcome = false;
            match root.sync_from_backend() {
                Ok(outcomes) => {
                    for outcome in outcomes {
                        saw_watcher_outcome = true;
                        if !matches!(outcome, WatcherOutcome::CancelRoot) {
                            self.pending_subscription_roots
                                .insert(root.canonical_path().display().to_string());
                        }
                        self.triggers
                            .record_watcher_outcome(root.canonical_path(), &outcome);
                        if matches!(outcome, WatcherOutcome::CancelRoot) {
                            self.triggers.remove_root(root.canonical_path());
                            canceled_during_poll = true;
                        }
                    }
                }
                Err(err) => {
                    if err.kind() == std::io::ErrorKind::PermissionDenied {
                        root.cancel_with_failure_reason(format!(
                            "sync_from_backend({}) -> {}. Root is inaccessible; cancelling watch",
                            root.canonical_path().display(),
                            err
                        ));
                    } else {
                        root.set_warning(Some(format!(
                            "sync_from_backend({}) -> {}. Marking this portion of the tree deleted",
                            root.canonical_path().display(),
                            err
                        )));
                    }
                    errors.push(format!(
                        "failed to process watcher events for {}: {err}",
                        root.canonical_path().display()
                    ));
                    continue;
                }
            }

            if canceled_during_poll {
                self.purge_root_subscriptions(root.canonical_path());
                if let Err(err) = self.persist_state() {
                    errors.push(format!(
                        "failed to persist statefile after cancel for {}: {err}",
                        root.canonical_path().display()
                    ));
                }
                if let Err(err) = self.sync_cpp_delegate() {
                    errors.push(format!(
                        "failed to sync delegated C++ daemon after cancel for {}: {err}",
                        root.canonical_path().display()
                    ));
                }
                continue;
            }

            if root.is_canceled() {
                self.triggers.remove_root(root.canonical_path());
                self.purge_root_subscriptions(root.canonical_path());
                if let Err(err) = self.persist_state() {
                    errors.push(format!(
                        "failed to persist statefile after cancel for {}: {err}",
                        root.canonical_path().display()
                    ));
                }
                if let Err(err) = self.sync_cpp_delegate() {
                    errors.push(format!(
                        "failed to sync delegated C++ daemon after cancel for {}: {err}",
                        root.canonical_path().display()
                    ));
                }
                continue;
            }

            let has_triggers = !self.triggers.list(root.canonical_path()).is_empty();
            let has_subscribers = self.has_subscribers_for_root(root.canonical_path());
            let should_reap_idle = match root.should_reap_idle(has_triggers, has_subscribers) {
                Ok(should_reap_idle) => should_reap_idle,
                Err(err) => {
                    errors.push(format!(
                        "failed to read idle reap config for {}: {err}",
                        root.canonical_path().display()
                    ));
                    continue;
                }
            };
            if should_reap_idle {
                root.cancel_with_failure_reason(
                    "root was idle for longer than idle_reap_age_seconds".to_string(),
                );
                self.triggers.remove_root(root.canonical_path());
                self.purge_root_subscriptions(root.canonical_path());
                if let Err(err) = self.persist_state() {
                    errors.push(format!(
                        "failed to persist statefile after idle reap for {}: {err}",
                        root.canonical_path().display()
                    ));
                }
                if let Err(err) = self.sync_cpp_delegate() {
                    errors.push(format!(
                        "failed to sync delegated C++ daemon after idle reap for {}: {err}",
                        root.canonical_path().display()
                    ));
                }
                continue;
            }

            let gc_age = match root.gc_age_seconds() {
                Ok(gc_age) => gc_age,
                Err(err) => {
                    errors.push(format!(
                        "failed to read gc_age_seconds config for {}: {err}",
                        root.canonical_path().display()
                    ));
                    continue;
                }
            };
            let gc_interval = match root.gc_interval_seconds() {
                Ok(gc_interval) => gc_interval,
                Err(err) => {
                    errors.push(format!(
                        "failed to read gc_interval_seconds config for {}: {err}",
                        root.canonical_path().display()
                    ));
                    continue;
                }
            };

            root.view().consider_age_out(gc_age, gc_interval);

            let settle_ready = root.poll_settle_ready(Duration::from_millis(25));
            let has_pending_triggers = self.triggers.has_pending(root.canonical_path());
            let trigger_overlap_ready =
                has_pending_triggers && self.triggers.has_running(root.canonical_path());
            let test_seam_ready = !root.has_backend() && has_pending_triggers;
            let warning_update_ready = saw_watcher_outcome && root.warning().is_some();
            // A regular watcher event must wake subscriptions on its own.
            // Previously only settle/trigger/warning paths emitted updates,
            // which could leave a successfully established subscription
            // silent forever after an ordinary filesystem change.
            if saw_watcher_outcome
                || settle_ready
                || trigger_overlap_ready
                || test_seam_ready
                || warning_update_ready
            {
                if let Err(err) = self
                    .triggers
                    .execute_pending(root.canonical_path(), root.view())
                {
                    errors.push(format!(
                        "trigger execution failed for {}: {err}",
                        root.canonical_path().display()
                    ));
                }
                self.queue_live_subscription_updates_for_root(&root);
            }
        }
        errors
    }

    pub fn should_proxy_saved_state_subscription(&self, request: &[serde_json::Value]) -> bool {
        self.cpp_delegate.is_some()
            && request.first().and_then(Value::as_str) == Some(COMMAND_SUBSCRIBE)
            && request.get(3).is_some_and(query_requests_scm)
            && request
                .get(3)
                .and_then(Value::as_object)
                .and_then(|query| query.get("since"))
                .and_then(Value::as_object)
                .and_then(|since| since.get("scm"))
                .and_then(Value::as_object)
                .is_some_and(|scm| scm.get("saved-state").is_some())
    }

    #[cfg(unix)]
    pub fn open_cpp_delegate_stream(&self) -> std::io::Result<Option<UnixStream>> {
        self.cpp_delegate
            .as_ref()
            .map(|delegate| delegate.connect())
            .transpose()
    }

    pub fn configure_cpp_delegate(&mut self, delegate: CppDelegate) -> std::io::Result<()> {
        self.cpp_delegate = Some(delegate);
        self.sync_cpp_delegate()
    }

    fn persist_state(&self) -> std::io::Result<()> {
        let Some(path) = self.statefile.as_ref() else {
            return Ok(());
        };
        persistence::save_statefile(path, &self.roots, &self.triggers)
    }

    fn sync_cpp_delegate(&self) -> std::io::Result<()> {
        let Some(delegate) = self.cpp_delegate.as_ref() else {
            return Ok(());
        };
        delegate.sync(&self.roots, &self.triggers)
    }

    pub fn persist_and_sync(&self) -> std::io::Result<()> {
        self.persist_state()?;
        self.sync_cpp_delegate()
    }

    fn has_subscribers_for_root(&self, root: &std::path::Path) -> bool {
        let root = root.display().to_string();
        self.default_session
            .subscriptions()
            .subscriptions
            .values()
            .any(|entry| entry.root == root)
            || self
                .daemon_session_roots
                .values()
                .any(|roots| roots.contains(&root))
    }

    fn purge_root_subscriptions(&mut self, root: &std::path::Path) {
        self.cancel_root_daemon_subscriptions(root);
        let root = root.display().to_string();
        self.default_session.remove_subscriptions_for_root(&root);
        self.daemon_session_roots.retain(|_, roots| {
            roots.remove(&root);
            !roots.is_empty()
        });
    }

    fn prune_inactive_subscriptions(&self, session: &mut ClientSession) {
        let inactive_roots = session
            .subscriptions()
            .subscriptions
            .values()
            .filter(|entry| {
                self.roots
                    .resolve_existing(&entry.root)
                    .ok()
                    .flatten()
                    .is_none()
            })
            .map(|entry| entry.root.clone())
            .collect::<BTreeSet<_>>();
        for root in inactive_roots {
            session.remove_subscriptions_for_root(&root);
        }
    }
}

pub fn handle_client_mode_request(
    request: &[serde_json::Value],
    sockname: &str,
) -> Option<Vec<serde_json::Value>> {
    let cmd = match validate_request_slice(request) {
        Ok(cmd) => cmd,
        Err(err) => return Some(vec![err]),
    };
    match cmd {
        COMMAND_VERSION => Some(vec![version_response(request)]),
        COMMAND_LIST_CAPABILITIES => Some(vec![json!({
            "version": crate::PACKAGE_VERSION,
            "capabilities": capability_list(),
        })]),
        COMMAND_GET_SOCKNAME => Some(vec![get_sockname_response(sockname)]),
        COMMAND_FIND => Some(vec![handle_client_mode_find(request)]),
        COMMAND_QUERY if !request.get(2).is_some_and(query_requests_scm) => {
            Some(vec![handle_client_mode_query(request)])
        }
        _ => None,
    }
}

fn get_sockname_response(sockname: &str) -> serde_json::Value {
    json!({
        "version": crate::PACKAGE_VERSION,
        "sockname": sockname,
        "unix_domain": sockname,
    })
}

fn unknown_command(cmd: &str) -> serde_json::Value {
    json!({
        "version":crate::PACKAGE_VERSION,
        "error": format!("watchman::CommandValidationError: failed to validate command: unknown command {}", cmd)
    })
}

pub fn parse_untyped_request(
    request: serde_json::Value,
) -> Result<Vec<serde_json::Value>, serde_json::Value> {
    let serde_json::Value::Array(request) = request else {
        return Err(command_validation_error(
            "invalid command (expected an array with some elements!)",
        ));
    };

    validate_request_slice(&request).map_err(|err| err.clone())?;
    Ok(request)
}

fn validate_request_slice(request: &[serde_json::Value]) -> Result<&str, serde_json::Value> {
    if request.is_empty() {
        return Err(command_validation_error(
            "invalid command (expected an array with some elements!)",
        ));
    }

    request
        .first()
        .and_then(|value| value.as_str())
        .ok_or_else(|| {
            command_validation_error("invalid command: expected element 0 to be the command name")
        })
}

fn command_validation_error(message: &str) -> serde_json::Value {
    json!({
        "version": crate::PACKAGE_VERSION,
        "error": format!("watchman::CommandValidationError: failed to validate command: {message}")
    })
}

fn handle_client_mode_find(request: &[serde_json::Value]) -> serde_json::Value {
    if request.len() < 2 {
        return command_error("not enough arguments for 'find'");
    }

    let Some(root) = resolve_root_for_client_mode(request) else {
        return command_error(&watched_root_resolution_error(request));
    };

    let query = match build_legacy_find_query(request, 2, true) {
        Ok(query) => inject_relative_root(&query, root.relative_path.as_deref()),
        Err(err) => return query_parse_error(&err),
    };

    let response = crate::query::execute_query(root.root.view(), &query, None, &[], None, false);
    json!({
        "version": crate::PACKAGE_VERSION,
        "clock": response["clock"].clone(),
        "files": response["files"].clone(),
    })
}

fn handle_client_mode_query(request: &[serde_json::Value]) -> serde_json::Value {
    if request.len() != 3 {
        return command_error("wrong number of arguments for 'query', expected 3");
    }

    let Some(root) = resolve_root_for_client_mode(request) else {
        return command_error(&watched_root_resolution_error(request));
    };
    let Some(query) = request.get(2) else {
        return command_error("expected query object as third argument");
    };

    let query = inject_relative_root(query, root.relative_path.as_deref());
    crate::query::execute_query(root.root.view(), &query, None, &[], None, false)
}

fn resolve_root_for_client_mode(request: &[serde_json::Value]) -> Option<RootResolution> {
    let path = request_path(request)?;
    let mut roots = RootRegistry::default();
    let resolution = roots.watch_project_path(path).ok()?;
    resolution.root.mark_ready();
    Some(resolution)
}

fn inject_relative_root(
    query: &serde_json::Value,
    relative_path: Option<&std::path::Path>,
) -> serde_json::Value {
    let Some(relative_path) = relative_path else {
        return query.clone();
    };
    let Some(query_obj) = query.as_object() else {
        return query.clone();
    };

    let mut query_obj = query_obj.clone();
    let relative_root = match query_obj
        .get("relative_root")
        .and_then(|value| value.as_str())
    {
        Some(existing) => relative_path.join(existing),
        None => relative_path.to_path_buf(),
    };
    query_obj.insert(
        "relative_root".to_string(),
        json!(relative_root.to_string_lossy().into_owned()),
    );
    serde_json::Value::Object(query_obj)
}

fn command_error(message: &str) -> serde_json::Value {
    json!({"version":crate::PACKAGE_VERSION, "error": message})
}

fn attach_root_warning(response: &mut serde_json::Value, warning: Option<String>) {
    let Some(warning) = warning else {
        return;
    };
    if let Some(object) = response.as_object_mut() {
        object.insert("warning".to_string(), json!(warning));
    }
}

fn query_parse_error(message: &str) -> serde_json::Value {
    json!({
        "version": crate::PACKAGE_VERSION,
        "error": format!("watchman::QueryParseError: failed to parse query: {message}")
    })
}

fn query_error(message: &str) -> serde_json::Value {
    if message.starts_with("watchman::") {
        return command_error(message);
    }
    query_parse_error(message)
}

fn request_path(request: &[serde_json::Value]) -> Option<&str> {
    request.get(1).and_then(|value| value.as_str())
}

fn request_root_path(request: &[serde_json::Value]) -> Result<&str, &'static str> {
    let Some(path) = request_path(request) else {
        return Err("second argument must be a string expressing an absolute root path");
    };
    if !Path::new(path).is_absolute() {
        return Err("root path must be absolute");
    }
    Ok(path)
}

fn build_legacy_trigger_definition(request: &[Value]) -> Result<Value, String> {
    let name = request
        .get(2)
        .and_then(|value| value.as_str())
        .ok_or_else(|| "expected trigger name as third argument".to_string())?;
    let separator = request
        .iter()
        .enumerate()
        .skip(3)
        .find_map(|(index, value)| (value.as_str() == Some("--")).then_some(index))
        .ok_or_else(|| "no command was specified".to_string())?;
    let mut terms = Vec::new();
    for value in &request[3..separator] {
        let pattern = value
            .as_str()
            .ok_or_else(|| "legacy trigger patterns must be strings".to_string())?;
        terms.push(json!(["match", pattern, "wholename"]));
    }

    if separator + 1 >= request.len() {
        return Err("no command was specified".to_string());
    }
    let mut command = Vec::new();
    for value in &request[(separator + 1)..] {
        let arg = value.as_str().ok_or_else(|| {
            "failed to parse query: rule @ position 4 is not a string value".to_string()
        })?;
        command.push(Value::String(arg.to_string()));
    }

    let mut expression = vec![Value::String("anyof".to_string())];
    expression.extend(terms);

    Ok(json!({
        "name": name,
        "append_files": true,
        "stdin": ["name", "exists", "new", "size", "mode"],
        "expression": expression,
        "command": command,
    }))
}

fn build_legacy_find_query(
    request: &[Value],
    start: usize,
    client_mode: bool,
) -> Result<Value, String> {
    let mut include = true;
    let mut negated = false;
    let mut term_name = "match";
    let mut included_terms = Vec::new();
    let mut excluded_terms = Vec::new();

    for (index, value) in request.iter().enumerate().skip(start) {
        if value.as_str().is_none() {
            return Err(format!("rule @ position {} is not a string value", index));
        }
    }

    for value in request.iter().skip(start) {
        let arg = value.as_str().expect("checked above");
        if arg == "--" {
            break;
        }
        if arg == "-X" {
            include = false;
            continue;
        }
        if arg == "-I" {
            include = true;
            continue;
        }
        if arg == "!" {
            negated = true;
            continue;
        }
        if arg == "-P" {
            term_name = "ipcre";
            continue;
        }
        if arg == "-p" {
            term_name = "pcre";
            continue;
        }

        let mut term = json!([term_name, arg, "wholename"]);
        if negated {
            term = json!(["not", term]);
        }
        if include {
            included_terms.push(term);
        } else {
            excluded_terms.push(term);
        }
        negated = false;
        term_name = "match";
    }

    let expression = match (included_terms.is_empty(), excluded_terms.is_empty()) {
        (true, true) => None,
        (false, true) => Some(json!(prepend_anyof(included_terms))),
        (true, false) => Some(json!(["not", prepend_anyof(excluded_terms)])),
        (false, false) => Some(json!([
            "allof",
            ["not", prepend_anyof(excluded_terms)],
            prepend_anyof(included_terms)
        ])),
    };

    let mut query = serde_json::Map::new();
    if let Some(expression) = expression {
        query.insert("expression".to_string(), expression);
    }
    query.insert("fields".to_string(), json!(DEFAULT_LEGACY_FIND_FIELDS));
    if client_mode {
        query.insert("sync_timeout".to_string(), json!(0));
    }
    Ok(Value::Object(query))
}

fn prepend_anyof(mut terms: Vec<Value>) -> Vec<Value> {
    let mut expression = Vec::with_capacity(terms.len() + 1);
    expression.push(Value::String("anyof".to_string()));
    expression.append(&mut terms);
    expression
}

fn query_requests_scm(query: &Value) -> bool {
    query
        .as_object()
        .and_then(|query| query.get("since"))
        .and_then(|since| since.as_object())
        .and_then(|since| since.get("scm"))
        .is_some()
}

struct ResolvedScmQuery {
    clock: Value,
    saved_state_info: Option<Value>,
    changed_files: Option<BTreeSet<PathBuf>>,
    since_clock_override: Option<String>,
    always_include_directories_supported: bool,
}

fn resolve_scm_query(
    watched_root: &std::path::Path,
    query: &Value,
    current_clock: &str,
) -> Result<ResolvedScmQuery, String> {
    let query_object = query
        .as_object()
        .ok_or_else(|| "query must be an object".to_string())?;
    let since = query_object
        .get("since")
        .and_then(|since| since.as_object())
        .ok_or_else(|| "source control clock must be an object".to_string())?;
    let scm = since
        .get("scm")
        .and_then(|scm| scm.as_object())
        .ok_or_else(|| "source control clock must be an object".to_string())?;
    let prior_clock = since
        .get("clock")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let prior_mergebase = scm.get("mergebase").and_then(Value::as_str);
    let mergebase_with = scm
        .get("mergebase-with")
        .and_then(Value::as_str)
        .ok_or_else(|| "key 'mergebase-with' is not present in this json object".to_string())?;
    let request_id = match query_object.get("request_id") {
        Some(Value::String(request_id)) => Some(request_id.as_str()),
        Some(_) => return Err("'request_id' must be a string".to_string()),
        None => None,
    };
    let ScmQueryResult {
        mergebase_with,
        mergebase,
        changed_files,
        always_include_directories_supported,
    } = crate::scm::query_changed_files(watched_root, mergebase_with, request_id)?;
    let mut changed_files = Some(changed_files);

    let mut saved_state_info = None;
    let mut saved_state_clock = None;
    if let Some(saved_state) = scm.get("saved-state").and_then(Value::as_object) {
        let lookup =
            crate::saved_state::lookup_local_saved_state(watched_root, saved_state, &mergebase)?;
        if let Some(commit_id) = lookup.commit_id.as_deref() {
            changed_files = Some(crate::scm::changed_files_since(watched_root, commit_id)?);
        } else if query_object
            .get("fail_if_no_saved_state")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return Err(
                "watchman::QueryExecError: query failed: The merge base changed but no corresponding saved state was found for the new merge base. fail_if_no_saved_state was set in the query so treating this as an error"
                    .to_string(),
            );
        } else {
            changed_files = None;
        }
        saved_state_clock = Some(lookup.clock_saved_state);
        saved_state_info = Some(lookup.info);
    }

    let since_clock_override =
        if saved_state_info.is_none() && prior_mergebase == Some(mergebase.as_str()) {
            prior_clock
        } else {
            None
        };
    if since_clock_override.is_some() {
        changed_files = None;
    }

    let mut scm_payload = serde_json::Map::new();
    scm_payload.insert("mergebase".to_string(), json!(mergebase));
    scm_payload.insert("mergebase-with".to_string(), json!(mergebase_with));
    if let Some(saved_state_clock) = saved_state_clock {
        scm_payload.insert("saved-state".to_string(), saved_state_clock);
    }

    Ok(ResolvedScmQuery {
        clock: json!({"clock": current_clock, "scm": scm_payload}),
        saved_state_info,
        changed_files,
        since_clock_override,
        always_include_directories_supported,
    })
}

fn subscribe_policies(
    query: Option<&serde_json::Value>,
) -> (
    std::collections::BTreeSet<String>,
    std::collections::BTreeSet<String>,
    bool,
) {
    let Some(query) = query.and_then(|value| value.as_object()) else {
        return (Default::default(), Default::default(), false);
    };
    let defer = query
        .get("defer")
        .and_then(serde_json::Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    let drop = query
        .get("drop")
        .and_then(serde_json::Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    let defer_vcs = query
        .get("defer_vcs")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true);
    (defer, drop, defer_vcs)
}

fn parse_subscription_selection(
    raw: &serde_json::Value,
) -> Result<std::collections::BTreeSet<String>, String> {
    let Some(entries) = raw.as_array() else {
        return Err(
            "the subscriptions option passed to 'flush-subscriptions' must be an array".to_string(),
        );
    };
    let mut out = std::collections::BTreeSet::new();
    for entry in entries {
        let Some(name) = entry.as_str() else {
            return Err(
                "the subscriptions option passed to 'flush-subscriptions' must contain strings"
                    .to_string(),
            );
        };
        out.insert(name.to_string());
    }
    Ok(out)
}

fn vcs_lock_exists(root: &std::path::Path) -> bool {
    root.join(".hg/wlock").exists()
}

fn scm_initial_since(clock: &Value) -> Value {
    let scm = clock
        .get("scm")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut initial_scm = serde_json::Map::new();
    if let Some(mergebase_with) = scm.get("mergebase-with") {
        initial_scm.insert("mergebase-with".to_string(), mergebase_with.clone());
    }
    initial_scm.insert("mergebase".to_string(), json!(""));
    json!({
        "clock": clock.get("clock").cloned().unwrap_or_else(|| json!("")),
        "scm": initial_scm,
    })
}

fn wrap_name_string_files(files: Value) -> Value {
    let Value::Array(files) = files else {
        return files;
    };
    Value::Array(
        files
            .into_iter()
            .map(|file| match file {
                Value::String(name) => json!({"name": name}),
                other => other,
            })
            .collect(),
    )
}

fn subscribe_response(
    name: &str,
    clock: Value,
    asserted_states: Vec<String>,
    saved_state_info: Option<Value>,
) -> Value {
    let mut response = json!({
        "version":crate::PACKAGE_VERSION,
        "subscribe":name,
        "clock":clock,
        "asserted-states":asserted_states,
    });
    if let Some(saved_state_info) = saved_state_info {
        response["saved-state-info"] = saved_state_info;
    }
    response
}

fn subscribe_duplicate_warning_response(
    name: &str,
    clock: Value,
    asserted_states: Vec<String>,
) -> Value {
    let mut response = subscribe_response(name, clock, asserted_states, None);
    response["warning"] = json!(format!("subscription name '{}' is not unique", name));
    response
}

fn duplicate_subscription_response(
    root: &crate::root::WatchedRoot,
    name: &str,
    clock: Value,
    asserted_states: Vec<String>,
    reject_when_enforced: bool,
) -> Value {
    match root.enforce_unique_subscription_names() {
        Ok(true) if reject_when_enforced => {
            command_error(&format!("subscription name '{}' is not unique", name))
        }
        Ok(_) => subscribe_duplicate_warning_response(name, clock, asserted_states),
        Err(err) => command_error(&format!("failed to load config: {err}")),
    }
}

fn unilateral_response(
    name: &str,
    root: &std::path::Path,
    is_fresh_instance: bool,
    clock: Value,
    since: Option<Value>,
    saved_state_info: Option<Value>,
    files: Value,
) -> Value {
    let mut response = json!({
        "version":crate::PACKAGE_VERSION,
        "subscription":name,
        "root":root,
        "unilateral":true,
        "is_fresh_instance":is_fresh_instance,
        "clock":clock,
    });
    if !files.as_array().is_some_and(Vec::is_empty) {
        response["files"] = files;
    }
    if let Some(since) = since {
        response["since"] = since;
    }
    if let Some(saved_state_info) = saved_state_info {
        response["saved-state-info"] = saved_state_info;
    }
    response
}

fn subscription_query_for_delivery(query: &Value, since: &Value) -> Value {
    let mut query = query.as_object().cloned().unwrap_or_default();
    query.insert("since".to_string(), since.clone());
    Value::Object(query)
}

fn version_response(request: &[serde_json::Value]) -> serde_json::Value {
    let options = request.get(1).and_then(|v| v.as_object());
    let optional = options
        .and_then(|m| m.get("optional"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let required = options
        .and_then(|m| m.get("required"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let requested_capabilities = !optional.is_empty() || !required.is_empty();

    let mut capabilities = serde_json::Map::new();
    for name in optional.iter().chain(required.iter()) {
        if let Some(name) = name.as_str() {
            capabilities.insert(
                name.to_string(),
                serde_json::Value::Bool(capability_supported(name)),
            );
        }
    }

    let unsupported_required: Vec<String> = required
        .iter()
        .filter_map(|v| v.as_str())
        .filter(|name| !capability_supported(name))
        .map(ToOwned::to_owned)
        .collect();

    let mut response = serde_json::Map::new();
    response.insert(
        "version".to_string(),
        serde_json::Value::String(crate::PACKAGE_VERSION.to_string()),
    );
    response.insert(
        "buildinfo".to_string(),
        serde_json::Value::String(crate::BUILDINFO.to_string()),
    );
    if requested_capabilities {
        response.insert(
            "capabilities".to_string(),
            serde_json::Value::Object(capabilities),
        );
    }
    if !unsupported_required.is_empty() {
        response.insert(
            "error".to_string(),
            serde_json::Value::String(format!(
                "client required capabilities [{}] not supported by this server",
                unsupported_required.join(", ")
            )),
        );
    }
    serde_json::Value::Object(response)
}

fn capability_supported(name: &str) -> bool {
    name == WATCHER_CAPABILITY
        || EXTRA_WATCHER_CAPABILITIES.contains(&name)
        || EXTRA_CAPABILITIES.contains(&name)
        || SUPPORTED_CAPABILITIES.contains(&name)
}

fn capability_list() -> Vec<&'static str> {
    let mut capabilities = SUPPORTED_CAPABILITIES.to_vec();
    capabilities.push(WATCHER_CAPABILITY);
    capabilities.extend_from_slice(EXTRA_WATCHER_CAPABILITIES);
    capabilities.extend_from_slice(EXTRA_CAPABILITIES);
    capabilities
}

struct StateArgument {
    name: String,
    metadata: Option<Value>,
    sync_timeout: Option<u64>,
    notify_transition: bool,
}

fn parse_state_argument(
    request: &[serde_json::Value],
    command: &str,
) -> Result<StateArgument, String> {
    if request.len() != 3 {
        return Err(format!(
            "invalid number of arguments, expected 3, got {}",
            request.len()
        ));
    }

    let Some(state_arg) = request.get(2) else {
        return Err("state name is required".to_string());
    };

    if let Some(name) = state_arg.as_str() {
        return Ok(StateArgument {
            name: name.to_string(),
            metadata: None,
            sync_timeout: None,
            notify_transition: true,
        });
    }

    let Some(name) = state_arg
        .as_object()
        .and_then(|value| value.get("name"))
        .and_then(Value::as_str)
    else {
        return Err("state name is required".to_string());
    };

    let sync_timeout = state_arg.get("sync_timeout");
    let notify_transition = !(command == COMMAND_STATE_ENTER
        && sync_timeout.is_some()
        && sync_timeout.and_then(Value::as_i64).is_none()
        && sync_timeout.and_then(Value::as_u64).is_none());

    Ok(StateArgument {
        name: name.to_string(),
        metadata: state_arg.get("metadata").cloned(),
        sync_timeout: parse_state_sync_timeout_option(sync_timeout)?,
        notify_transition,
    })
}

fn parse_state_sync_timeout_option(sync_timeout: Option<&Value>) -> Result<Option<u64>, String> {
    let Some(sync_timeout) = sync_timeout else {
        return Ok(None);
    };

    if let Some(sync_timeout) = sync_timeout.as_i64() {
        return if sync_timeout < 0 {
            Err("sync_timeout must be >= 0".to_string())
        } else {
            Ok(Some(sync_timeout as u64))
        };
    }

    if let Some(sync_timeout) = sync_timeout.as_u64() {
        return Ok(Some(sync_timeout));
    }

    Ok(None)
}

fn parse_sync_timeout_option(
    options: Option<&Value>,
    command: &str,
) -> Result<Option<u64>, String> {
    let Some(sync_timeout) = options.and_then(|value| value.get("sync_timeout")) else {
        return Ok(None);
    };

    if let Some(sync_timeout) = sync_timeout.as_i64() {
        return if sync_timeout < 0 {
            Err(format!(
                "the sync_timeout option passed to '{}' must be a non-negative integer",
                command
            ))
        } else if sync_timeout as u64 > MAX_SYNC_TIMEOUT_MS {
            Err(format!(
                "the sync_timeout option passed to '{}' must be <= {}",
                command, MAX_SYNC_TIMEOUT_MS
            ))
        } else {
            Ok(Some(sync_timeout as u64))
        };
    }

    if let Some(sync_timeout) = sync_timeout.as_u64() {
        if sync_timeout > MAX_SYNC_TIMEOUT_MS {
            return Err(format!(
                "the sync_timeout option passed to '{}' must be <= {}",
                command, MAX_SYNC_TIMEOUT_MS
            ));
        }
        return Ok(Some(sync_timeout));
    }

    Err(format!(
        "the sync_timeout option passed to '{}' must be an integer",
        command
    ))
}

fn parse_flush_subscriptions_sync_timeout(options: Option<&Value>) -> Result<Option<u64>, String> {
    let Some(sync_timeout) = options.and_then(|value| value.get("sync_timeout")) else {
        return Err("'sync_timeout' must be an integer".to_string());
    };

    if let Some(sync_timeout) = sync_timeout.as_i64() {
        return if sync_timeout < 0 {
            Err(format!(
                "the sync_timeout option passed to '{}' must be a non-negative integer",
                COMMAND_FLUSH_SUBSCRIPTIONS
            ))
        } else if sync_timeout as u64 > MAX_SYNC_TIMEOUT_MS {
            Err(format!(
                "the sync_timeout option passed to '{}' must be <= {}",
                COMMAND_FLUSH_SUBSCRIPTIONS, MAX_SYNC_TIMEOUT_MS
            ))
        } else {
            Ok(Some(sync_timeout as u64))
        };
    }

    if let Some(sync_timeout) = sync_timeout.as_u64() {
        if sync_timeout > MAX_SYNC_TIMEOUT_MS {
            return Err(format!(
                "the sync_timeout option passed to '{}' must be <= {}",
                COMMAND_FLUSH_SUBSCRIPTIONS, MAX_SYNC_TIMEOUT_MS
            ));
        }
        return Ok(Some(sync_timeout));
    }

    Err("'sync_timeout' must be an integer".to_string())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::process::Command;

    use super::handle_client_mode_request;
    use super::{parse_flush_subscriptions_sync_timeout, parse_sync_timeout_option};
    use crate::delegate::CppDelegate;
    use crate::session::ClientSession;
    use crate::watcher::{FileChange, FileChangeKind, WatcherOutcome};
    use serde_json::json;

    #[test]
    fn parse_sync_timeout_rejects_large_u64_values() {
        let options = json!({"sync_timeout": u64::MAX});

        assert!(
            parse_sync_timeout_option(Some(&options), "flush-subscriptions")
                .unwrap_err()
                .contains("must be <=")
        );
    }

    #[test]
    fn parse_flush_subscriptions_sync_timeout_requires_integer_shape() {
        assert_eq!(
            parse_flush_subscriptions_sync_timeout(Some(&json!("bad"))).unwrap_err(),
            "'sync_timeout' must be an integer"
        );
        assert_eq!(
            parse_flush_subscriptions_sync_timeout(Some(&json!({}))).unwrap_err(),
            "'sync_timeout' must be an integer"
        );
    }

    #[test]
    fn saved_state_subscribe_proxy_gate_requires_delegate_and_saved_state_scm_since() {
        let request = vec![
            json!("subscribe"),
            json!("/tmp/root"),
            json!("saved_state_sub"),
            json!({
                "fields": ["name"],
                "since": {
                    "scm": {
                        "mergebase-with": "main",
                        "saved-state": {
                            "storage": "local",
                            "config": {
                                "project": "demo",
                                "local-storage-path": "/tmp/cache"
                            }
                        }
                    }
                }
            }),
        ];

        let mut state = super::ProtocolState::default();
        assert!(!state.should_proxy_saved_state_subscription(&request));

        state.cpp_delegate = Some(CppDelegate::for_rust_daemon(
            PathBuf::from("/tmp/watchman.sock").as_path(),
            None,
            None,
            None,
        ));
        assert!(state.should_proxy_saved_state_subscription(&request));

        let non_saved_state = vec![
            json!("subscribe"),
            json!("/tmp/root"),
            json!("plain_scm_sub"),
            json!({
                "fields": ["name"],
                "since": {
                    "scm": {
                        "mergebase-with": "main"
                    }
                }
            }),
        ];
        assert!(!state.should_proxy_saved_state_subscription(&non_saved_state));
    }

    #[test]
    fn client_mode_get_sockname_matches_unix_response_shape() {
        let responses =
            handle_client_mode_request(&[json!("get-sockname")], "/tmp/watchman.sock").unwrap();

        assert_eq!(
            responses,
            vec![json!({
                "version": crate::PACKAGE_VERSION,
                "sockname": "/tmp/watchman.sock",
                "unix_domain": "/tmp/watchman.sock",
            })]
        );
    }

    #[test]
    fn duplicate_subscribe_surfaces_invalid_enforcement_config() {
        let root = std::env::temp_dir().join(format!(
            "watchman-duplicate-sub-config-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join(".watchmanconfig"),
            br#"{"enforce_unique_subscription_names":"yes"}
"#,
        )
        .unwrap();

        let mut state = super::ProtocolState::default();
        let mut session = ClientSession::default();

        let _ = state.handle_request_for_session(
            &mut session,
            &[json!("watch-project"), json!(root)],
            "/tmp/sock",
        );
        let _ = state.handle_request_for_session(
            &mut session,
            &[
                json!("subscribe"),
                json!(root),
                json!("sub"),
                json!({"fields": ["name"]}),
            ],
            "/tmp/sock",
        );

        let duplicate = state.handle_request_for_session(
            &mut session,
            &[
                json!("subscribe"),
                json!(root),
                json!("sub"),
                json!({"fields": ["name"]}),
            ],
            "/tmp/sock",
        );

        assert_eq!(
            duplicate.envelopes()[0]["error"],
            json!(
                "failed to load config: Expected config value enforce_unique_subscription_names to be a boolean"
            )
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn duplicate_subscribe_with_enforcement_enabled_returns_error_without_unilateral() {
        let root = std::env::temp_dir().join(format!(
            "watchman-duplicate-sub-enforced-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join(".watchmanconfig"),
            br#"{"enforce_unique_subscription_names":true}
"#,
        )
        .unwrap();

        let mut state = super::ProtocolState::default();
        let mut session = ClientSession::default();

        let _ = state.handle_request_for_session(
            &mut session,
            &[json!("watch-project"), json!(root.clone())],
            "/tmp/sock",
        );
        let initial = state
            .handle_request_for_session(
                &mut session,
                &[
                    json!("subscribe"),
                    json!(root.clone()),
                    json!("sub"),
                    json!({"fields": ["name"]}),
                ],
                "/tmp/sock",
            )
            .envelopes();
        assert_eq!(initial.len(), 2);

        let original = session
            .subscriptions()
            .subscriptions
            .get("sub")
            .expect("original subscription should exist")
            .clone();

        let duplicate = state
            .handle_request_for_session(
                &mut session,
                &[
                    json!("subscribe"),
                    json!(root.clone()),
                    json!("sub"),
                    json!({"fields": ["name"]}),
                ],
                "/tmp/sock",
            )
            .envelopes();

        assert_eq!(duplicate.len(), 1);
        assert_eq!(
            duplicate[0]["error"],
            json!("subscription name 'sub' is not unique")
        );
        assert!(duplicate[0].get("unilateral").is_none());
        assert!(duplicate[0].get("subscription").is_none());

        let current = session
            .subscriptions()
            .subscriptions
            .get("sub")
            .expect("duplicate subscribe must preserve original subscription");
        assert_eq!(session.subscriptions().subscriptions.len(), 1);
        assert_eq!(current.root, original.root);
        assert_eq!(current.query, original.query);
        assert_eq!(current.since, original.since);
        assert_eq!(current.since_clock, original.since_clock);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn duplicate_scm_subscribe_with_enforcement_enabled_returns_error_without_unilateral() {
        if !tool_available("git") {
            return;
        }

        let root = std::env::temp_dir().join(format!(
            "watchman-duplicate-scm-sub-enforced-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        run(&root, "git", &["init", "-b", "main"]);
        run(
            &root,
            "git",
            &["config", "user.email", "watchman@example.com"],
        );
        run(&root, "git", &["config", "user.name", "Watchman Test"]);
        std::fs::write(root.join("base.txt"), b"base\n").unwrap();
        std::fs::write(
            root.join(".watchmanconfig"),
            br#"{"enforce_unique_subscription_names":true}
"#,
        )
        .unwrap();
        run(&root, "git", &["add", "."]);
        run(&root, "git", &["commit", "-m", "base"]);
        run(&root, "git", &["checkout", "-b", "feature"]);
        std::fs::write(root.join("changed.txt"), b"changed\n").unwrap();
        run(&root, "git", &["add", "."]);
        run(&root, "git", &["commit", "-m", "changed"]);

        let mut state = super::ProtocolState::default();
        let mut session = ClientSession::default();
        let request = [
            json!("subscribe"),
            json!(root.clone()),
            json!("sub"),
            json!({"fields": ["name"], "since": {"scm": {"mergebase-with": "main"}}}),
        ];

        let _ = state.handle_request_for_session(
            &mut session,
            &[json!("watch-project"), json!(root.clone())],
            "/tmp/sock",
        );
        let initial = state
            .handle_request_for_session(&mut session, &request, "/tmp/sock")
            .envelopes();
        assert_eq!(initial.len(), 2);

        let original = session
            .subscriptions()
            .subscriptions
            .get("sub")
            .expect("original scm subscription should exist")
            .clone();

        let duplicate = state
            .handle_request_for_session(&mut session, &request, "/tmp/sock")
            .envelopes();

        assert_eq!(duplicate.len(), 1);
        assert_eq!(
            duplicate[0]["error"],
            json!("subscription name 'sub' is not unique")
        );
        assert!(duplicate[0].get("unilateral").is_none());
        assert!(duplicate[0].get("subscription").is_none());

        let current = session
            .subscriptions()
            .subscriptions
            .get("sub")
            .expect("duplicate scm subscribe must preserve original subscription");
        assert_eq!(session.subscriptions().subscriptions.len(), 1);
        assert_eq!(current.root, original.root);
        assert_eq!(current.query, original.query);
        assert_eq!(current.since, original.since);
        assert_eq!(current.since_clock, original.since_clock);

        let _ = std::fs::remove_dir_all(&root);
    }

    fn tool_available(tool: &str) -> bool {
        Command::new(tool)
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success())
    }

    fn run(root: &std::path::Path, program: &str, args: &[&str]) {
        let status = Command::new(program)
            .current_dir(root)
            .args(args)
            .status()
            .unwrap_or_else(|err| panic!("failed to run {program}: {err}"));
        assert!(
            status.success(),
            "command failed: {} {}",
            program,
            args.join(" ")
        );
    }

    #[test]
    fn state_enter_queues_subscription_event_for_other_daemon_session() {
        let root = std::env::temp_dir().join(format!(
            "watchman-state-enter-cross-session-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

        let mut state = super::ProtocolState::default();
        let mut subscriber = ClientSession::default();
        let mut owner = ClientSession::default();

        let _ = state.handle_request_for_session(
            &mut subscriber,
            &[json!("watch-project"), json!(root)],
            "/tmp/sock",
        );
        let _ = state.handle_request_for_session(
            &mut subscriber,
            &[
                json!("subscribe"),
                json!(root),
                json!("sub"),
                json!({"fields": ["name"], "defer": ["busy"]}),
            ],
            "/tmp/sock",
        );
        state.reconcile_daemon_session_subscriptions(1, &mut subscriber);

        let enter = state.handle_request_for_session(
            &mut owner,
            &[json!("state-enter"), json!(root), json!({"name": "busy"})],
            "/tmp/sock",
        );
        assert_eq!(enter.envelopes()[0]["state-enter"], json!("busy"));

        state.drain_daemon_session_unilateral(1, &mut subscriber);
        let queued = subscriber.poll_unilateral();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0]["subscription"], json!("sub"));
        assert_eq!(queued[0]["state-enter"], json!("busy"));
    }

    #[test]
    fn ordinary_watcher_changes_queue_live_subscription_updates() {
        let root = std::env::temp_dir().join(format!(
            "watchman-live-subscription-change-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time after epoch")
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create root");
        std::fs::write(root.join(".watchmanconfig"), "{}\n").expect("write root marker");

        let mut state = super::ProtocolState::default();
        let mut subscriber = ClientSession::default();
        let _ = state.handle_request_for_session(
            &mut subscriber,
            &[json!("watch-project"), json!(root)],
            "/tmp/sock",
        );
        let _ = state.handle_request_for_session(
            &mut subscriber,
            &[
                json!("subscribe"),
                json!(root),
                json!("sub"),
                json!({"fields": ["name"]}),
            ],
            "/tmp/sock",
        );
        state.reconcile_daemon_session_subscriptions(1, &mut subscriber);
        std::fs::write(root.join("changed.txt"), b"changed")
            .expect("create changed file before applying its watcher event");
        let _ = state.apply_watcher_outcome_for_test(
            &root,
            WatcherOutcome::ApplyEvents(vec![FileChange {
                path: root.join("changed.txt"),
                kind: FileChangeKind::Create,
            }]),
        );
        state.poll_runtime_activity();
        state.drain_daemon_session_unilateral(1, &mut subscriber);
        let queued = subscriber.poll_unilateral();
        // The real native watcher can report the write as well as this
        // explicit outcome. Duplicates are safe; missing the change is not.
        assert!(queued.iter().any(|envelope| {
            envelope["subscription"] == json!("sub") && envelope["files"] == json!(["changed.txt"])
        }));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn abandoned_state_queues_leave_event_for_other_daemon_session() {
        let root = std::env::temp_dir().join(format!(
            "watchman-state-cleanup-cross-session-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

        let mut state = super::ProtocolState::default();
        let mut subscriber = ClientSession::default();
        let mut owner = ClientSession::default();

        let _ = state.handle_request_for_session(
            &mut subscriber,
            &[json!("watch-project"), json!(root)],
            "/tmp/sock",
        );
        let _ = state.handle_request_for_session(
            &mut subscriber,
            &[
                json!("subscribe"),
                json!(root),
                json!("sub"),
                json!({"fields": ["name"], "defer": ["busy"]}),
            ],
            "/tmp/sock",
        );
        state.reconcile_daemon_session_subscriptions(1, &mut subscriber);

        let _ = state.handle_request_for_session(
            &mut owner,
            &[json!("state-enter"), json!(root), json!({"name": "busy"})],
            "/tmp/sock",
        );
        state.reconcile_daemon_session_subscriptions(2, &mut owner);
        state.drain_daemon_session_unilateral(1, &mut subscriber);
        let _ = subscriber.poll_unilateral();

        state.clear_daemon_session_subscriptions(2);
        state.drain_daemon_session_unilateral(1, &mut subscriber);
        let queued = subscriber.poll_unilateral();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0]["subscription"], json!("sub"));
        assert_eq!(queued[0]["state-leave"], json!("busy"));
    }

    #[test]
    fn daemon_session_delivery_overflow_terminates_only_slow_session() {
        let mut state = super::ProtocolState::default();
        state
            .daemon_session_subscriptions
            .insert(1, Default::default());
        state
            .daemon_session_subscriptions
            .insert(2, Default::default());

        state.queue_daemon_session_unilateral(
            1,
            (0..crate::session::MAX_PENDING_UNILATERAL).map(|index| json!({"index": index})),
        );
        state.queue_daemon_session_unilateral(2, vec![json!({"index": 1})]);
        assert_eq!(
            state
                .daemon_session_unilateral
                .get(&1)
                .expect("slow session queue")
                .len(),
            crate::session::MAX_PENDING_UNILATERAL
        );

        state.queue_daemon_session_unilateral(1, vec![json!({"index": 256})]);
        assert!(state.daemon_session_overflowed.contains(&1));
        assert!(!state.daemon_session_overflowed.contains(&2));

        let mut slow = ClientSession::default();
        assert!(state.drain_daemon_session_unilateral(1, &mut slow));

        state.queue_daemon_session_unilateral(2, vec![json!({"index": 2})]);
        let mut healthy = ClientSession::default();
        assert!(!state.drain_daemon_session_unilateral(2, &mut healthy));
        assert_eq!(healthy.poll_unilateral().len(), 2);
    }
}
</file>

<file path="TODO.md">
# Implementation TODO

This checklist decomposes [`PLAN.md`](PLAN.md) into focused, independently
verified commits. One checked implementation item corresponds to one commit;
the relevant gate must pass before it is checked.

Legend: `[x]` verified complete, `[~]` in progress, `[ ]` not started, and
`[?]` deferred pending an external prerequisite or release authority.

## 0. Clean baseline

- [x] 0.1 Make `rustfmt.toml` stable-compatible and format the existing tree
  (`895dac4`; `cargo fmt --check`).
- [x] 0.2 Apply the existing mechanical Clippy fixes in `diag.rs`, `logging.rs`,
  `rage/mod.rs`, and `root.rs` (`cargo check -p watchman`; focused Clippy run
  advanced to the separately tracked 0.3 findings).
- [x] 0.3 Fix the initially exposed baseline Clippy findings without broad allows:
  protocol/subscription argument grouping, duplicate query branches, and
  portable socket-permission conversions (library/bin Clippy and focused
  query, protocol, subscription, and `serde_bser` tests).
- [x] 0.4 Give every root-discovery fixture an owned local root marker and prove
  ambient `/tmp/.git` state cannot affect it (focused tests and complete
  `protocol_surface` target).
- [x] 0.5.1 Replace the blocking `cpp_smoketest` serialization lock with a
  Tokio mutex so no guard blocks an executor thread across `await`.
- [x] 0.5.2 Fix the five remaining mechanical `cpp_smoketest` expression lints
  without broad allows (`cargo clippy -p watchman --test cpp_smoketest --
  -D warnings`).
- [x] 0.5.3 Expose shared integration-test support modules so each independently
  compiled test target does not report another target's helpers as dead code
  (`cargo clippy -p watchman --test config_access -- -D warnings`).
- [x] 0.5.4 Clear further integration/unit-test findings exposed by the full
  all-target gate (`cargo clippy --workspace --all-targets -- -D warnings`).
- [x] 0.6 Run the complete clean-baseline gate (`cargo build --workspace`;
  `cargo test --workspace` with global Git templates disabled to keep fixtures
  self-contained; `cargo fmt --check`; full workspace all-target Clippy).

Gate: `cargo build --workspace`; `cargo test --workspace`; `cargo fmt --check`;
`cargo clippy --workspace --all-targets -- -D warnings`.

## 1. Extract `watchman-client`

- [x] 1.1 Add the `watchman-client` 0.1.0 package skeleton and workspace/default
  member wiring (`cargo check -p watchman-client`; `cargo check --workspace`).
- [x] 1.2 Move the pure typed surface (`expr`, `fields`, `pdu`, and
  `query_result_type!`) and import/re-export it from the daemon (client tests,
  client/daemon Clippy, daemon query tests/docs, workspace check).
- [x] 1.3 Move the connector, request task, framing, subscriptions, discovery,
  and errors without introducing a dependency on `watchman` (client tests and
  Clippy, daemon discovery/client integration tests, workspace check).
- [x] 1.4 Split Windows named-pipe client code from the daemon-owned server and
  retain the old daemon transport path (`cargo check -p watchman-client
  --target x86_64-pc-windows-gnu`; native client tests/checks).
- [x] 1.5 Add complete compatibility re-exports for types, modules, prelude,
  and macro (`watchman::prelude` now forwards the client prelude directly;
  daemon docs/checks).
- [x] 1.6 Move examples and tests; add old/new import/type-identity compile
  fixtures and doctests (client tests/examples/Clippy, daemon compatibility
  fixture, both doc suites, workspace check).
- [x] 1.7 Separate client and daemon package documentation and describe the
  temporary migration path (`cargo test --doc` for both crates; workspace docs
  and links checked).
- [x] 1.8 Run the complete Phase 1 exit gate, including the full daemon suite
  outside the socket-restricted sandbox.

Gate: `cargo test -p watchman-client`; `cargo test -p watchman`;
`cargo test --doc -p watchman-client`; `cargo test --doc -p watchman`;
`cargo check --workspace`.

## 2. Harden `watchman-client`

- [x] 2.1 Add `Endpoint` and platform-neutral discovery precedence, including
  daemon compatibility and explicit/environment/CLI/PATH tests on Unix plus a
  Windows client cross-check.
- [x] 2.2 Preserve/deprecate the Unix compatibility resolver and migrate all
  workspace callers to `resolve_endpoint` (compatibility test, workspace
  all-target Clippy, native tests, Windows client cross-check).
- [x] 2.3 Add the private stream abstraction and Unix transport module with
  discovery-precedence and real Unix socket connection tests (client tests and
  Clippy, workspace check, Windows client cross-check).
- [~] 2.4 Move the Windows named-pipe transport into the private transport
  module, preserve compatibility exports, fix the process test, and review
  handle ownership. Client all-target Windows cross-check passes; runtime proof
  awaits the Windows CI slice in 2.9.
- [x] 2.5 Preserve typed discovery status/stderr, reject mixed or multiple
  stdout frames, and redact protocol/environment payloads from routine
  diagnostics (focused tests, client Clippy, Windows cross-check).
- [ ] 2.6 Bound BSER frames and test every split boundary, multiple/malformed
  frames, and oversized frames.
- [ ] 2.7 Deliver terminal task failures to queued requests and subscriptions;
  prove FIFO routing with unilateral interleaving.
- [ ] 2.8 Clean failed subscription routing state and make cancellation
  idempotent.
- [ ] 2.9 Correct platform documentation and add Windows named-pipe CI.

Gate: client and daemon suites on Unix, named-pipe process tests on Windows,
and `cargo test --workspace`.

## 3. `unison-fsmonitor` protocol core

- [ ] 3.1 Add the 0.1.0 library/binary package and process-test harness.
- [ ] 3.2 Implement bounded V1 lines/arguments and lossless percent/path codecs.
- [ ] 3.3 Add typed commands/responses and the sole checked/flushed stdout
  writer, keeping diagnostics on stderr.
- [ ] 3.4 Add the async backend trait, fake backend, opaque handles, bounded
  callback channel, and injectable limits.
- [ ] 3.5 Implement the monitor owner task, lazy selection, `VERSION`, and
  `DEBUG`.
- [ ] 3.6 Implement scan context and activation-before-`OK` semantics for
  `START`, `DIR`, `LINK`, and `DONE`.
- [ ] 3.7 Implement atomic `WAIT` registration/inspection and wait clearing.
- [ ] 3.8 Implement atomic `CHANGES` drains, deterministic coalescing, caps, and
  overflow-to-root.
- [ ] 3.9 Implement idempotent `RESET`, generations, late-event rejection,
  fatal protocol errors, and broken-stdout termination.
- [ ] 3.10 Cover command arity/state errors, encoding, replicas, races, wait
  cancellation, and stdout purity at process level.

Gate: `cargo test -p unison-fsmonitor --lib`;
`cargo test -p unison-fsmonitor --test protocol_process`;
`cargo clippy -p unison-fsmonitor --all-targets -- -D warnings`.

## 4. Registry and path normalization

- [ ] 4.1 Add physical watch keys/handles and exact-watch owner reference counts.
- [ ] 4.2 Add logical-to-physical mappings with per-owner routing and last-owner
  cleanup tests.
- [ ] 4.3 Normalize existing directory and file watches.
- [ ] 4.4 Normalize missing paths through the nearest existing ancestor.
- [ ] 4.5 Normalize followed links and reject logical `..` escapes.
- [ ] 4.6 Cover file roots, missing paths, links, sharing, reset, and stale
  generations with the fake backend.

Gate: the protocol-core gate plus focused registry and normalization tests.

## 5. Watchman backend

- [ ] 5.1 Implement and test lazy endpoint/executable/sibling/PATH selection and
  forced-versus-auto failure policy.
- [ ] 5.2 Resolve roots and subscribe after normalization, retaining pump state
  in opaque handles.
- [ ] 5.3 Route initial and ordinary batches for directory, file, missing, and
  followed-link watches.
- [ ] 5.4 Handle fresh instance, recrawl, state, cancellation, and subscription
  failure conservatively.
- [ ] 5.5 Cancel on last-owner removal with a timeout and prove `RESET`/exit
  remove subscriptions.
- [ ] 5.6 Implement injectable bounded recovery, conservative rescans, and fatal
  exhaustion.
- [ ] 5.7 Add isolated Watchman end-to-end coverage.

Gate: `cargo test -p unison-fsmonitor --test watchman_e2e -- --test-threads=1`;
client and daemon test suites.

## 6. Native backend

- [ ] 6.1 Implement recursive `notify` watches through the common registry.
- [ ] 6.2 Conservatively map all event kinds and overflow.
- [ ] 6.3 Cover files, missing paths, links, sharing, cleanup, and the common
  event matrix end to end.
- [ ] 6.4 Prove startup-only fallback and fatal runtime failure without hot
  switching.

Gate: `UNISON_FSMONITOR_BACKEND=notify cargo test -p unison-fsmonitor --test notify_e2e -- --test-threads=1`;
`cargo test -p unison-fsmonitor`.

## 7. Acceptance, CI, packaging, and documentation

- [ ] 7.1 Add shared isolated process fixtures with unique endpoints/roots,
  markers, timeouts, cleanup, and serialized environment mutation.
- [ ] 7.2 Cover the complete filesystem matrix, two replicas, independent drains,
  and resets with daemon/helper processes.
- [ ] 7.3 Cover daemon restart, successful recovery, and exhausted recovery.
- [ ] 7.4 Add ignored `UNISON_BIN` acceptance proving `-repeat watch` syncs
  without restarting Unison.
- [ ] 7.5 Run real-Unison forced-Watchman and forced-native acceptance on Linux
  and macOS CI.
- [ ] 7.6 Add Windows workspace and named-pipe acceptance without publishing an
  artifact before full helper end-to-end support.
- [ ] 7.7 Register both new packages at 0.1.0 in release configuration.
- [ ] 7.8 Package both binaries plus `LICENSE` for the Linux/macOS matrix and
  install both from the formula.
- [ ] 7.9 Add snapshot archive-content and unpacked executable smoke tests.
- [ ] 7.10 Update all affected docs for migration, install, discovery, fallback,
  logging, limits, recovery, troubleshooting, and support dimensions.
- [ ] 7.11 Run every final source, docs, install, snapshot, platform, and
  definition-of-done gate and audit each requirement against evidence.

## Deferrals and dependencies

- [?] Real-Unison local acceptance awaits `UNISON_BIN` when it is unavailable,
  but remains release-blocking for Linux/macOS.
- [?] Windows artifacts remain deferred until daemon/client/helper named-pipe
  end-to-end tests pass; documentation must say so meanwhile.
- [?] Actual release and Homebrew publication require release authority;
  configuration and snapshot verification do not.
- Dependency chain: `0 -> 1 -> 2 -> 3 -> 4`; Watchman and native backend work
  may then proceed independently before converging in section 7.
</file>

<file path="crates/watchman/src/daemon.rs">
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use crate::args::Args;
#[cfg(unix)]
use crate::config::Configuration;
use crate::logging;
#[cfg(windows)]
use crate::named_pipe::NamedPipeServer;
use crate::process_lock::ProcessLock;
use crate::protocol::{Encoding, ProtocolState};
use crate::session::ClientSession;
use crate::signals;
#[cfg(unix)]
use crate::socket_perms::{
    DirectoryHandle, SockAccess, apply_mode, apply_mode_to_directory, directory_mode,
    ensure_runtime_directory, owner_only_access, socket_mode, validate_directory_handle,
    validate_socket_fd, validate_socket_with_display,
};
use anyhow::Context;
use anyhow::anyhow;
#[cfg(unix)]
use nix::unistd::Uid;
use serde_json::json;
use std::io::ErrorKind;
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::fd::FromRawFd;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

const BSER_INT8: u8 = 0x03;
const BSER_INT16: u8 = 0x04;
const BSER_INT32: u8 = 0x05;
const BSER_INT64: u8 = 0x06;
const MAX_REQUEST_FRAME_BYTES: usize = 16 * 1024 * 1024;
#[cfg(unix)]
const PROXY_IO_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

#[cfg(unix)]
fn apply_socket_timeout(result: std::io::Result<()>, operation: &str) -> anyhow::Result<()> {
    match result {
        Ok(()) => Ok(()),
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::PermissionDenied | ErrorKind::Unsupported
            ) =>
        {
            let _ = operation;
            Ok(())
        }
        Err(err) => Err(err.into()),
    }
}

#[cfg(unix)]
pub fn set_unix_stream_read_timeout(
    stream: &std::os::unix::net::UnixStream,
    duration: Option<std::time::Duration>,
) -> anyhow::Result<()> {
    apply_socket_timeout(stream.set_read_timeout(duration), "read")
}

#[cfg(unix)]
pub fn set_unix_stream_write_timeout(
    stream: &std::os::unix::net::UnixStream,
    duration: Option<std::time::Duration>,
) -> anyhow::Result<()> {
    apply_socket_timeout(stream.set_write_timeout(duration), "write")
}

struct SessionCleanup {
    state: Arc<Mutex<ProtocolState>>,
    session_id: u64,
}

enum ReadRequestResult {
    Request(Vec<u8>),
    Idle,
    Closed,
}

impl Drop for SessionCleanup {
    fn drop(&mut self) {
        self.state
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clear_daemon_session_subscriptions(self.session_id);
    }
}

pub fn run_foreground(args: Args) -> anyhow::Result<()> {
    let _process_lock = acquire_lock(&args)?;
    publish_pid(&args, _process_lock.as_ref())?;
    serve(args, None)
}

#[cfg(unix)]
pub fn spawn_background(args: Args) -> anyhow::Result<()> {
    let process_lock = acquire_lock(&args)?;
    let (mut parent_pipe, mut child_fd) = startup_status_pipe()?;

    unsafe {
        let first = libc::fork();
        if first < 0 {
            return Err(std::io::Error::last_os_error()).context("first fork failed");
        }
        if first > 0 {
            drop(child_fd);
            wait_for_startup_status(&mut parent_pipe, first)?;
            return Ok(());
        }

        drop(parent_pipe);

        if libc::setsid() == -1 {
            let err = std::io::Error::last_os_error();
            let _ = write_startup_status(
                &mut child_fd,
                Err(anyhow::Error::new(err).context("setsid failed")),
            );
            return Err(std::io::Error::last_os_error()).context("setsid failed");
        }

        let second = libc::fork();
        if second < 0 {
            let err = std::io::Error::last_os_error();
            let _ = write_startup_status(
                &mut child_fd,
                Err(anyhow::Error::new(err).context("second fork failed")),
            );
            return Err(std::io::Error::last_os_error()).context("second fork failed");
        }
        if second > 0 {
            libc::_exit(0);
        }
    }

    let result = (|| -> anyhow::Result<()> {
        std::env::set_current_dir("/").context("failed to chdir to root")?;
        detach_stdio_to_dev_null(args.verbose)?;
        publish_pid(&args, process_lock.as_ref())?;
        serve(args, Some(&mut child_fd))
    })();
    if let Err(err) = &result {
        let _ = write_startup_status(&mut child_fd, Err(anyhow!(err.to_string())));
    }
    result
}

#[cfg(windows)]
pub fn spawn_background(args: Args) -> anyhow::Result<()> {
    let pipe_path = args
        .named_pipe_path
        .as_deref()
        .context("Windows daemon requires --named-pipe-path")?;
    let executable = std::env::current_exe().context("resolving the watchman executable path")?;
    let mut command = std::process::Command::new(executable);
    command
        .arg("--foreground")
        .arg("--named-pipe-path")
        .arg(pipe_path);
    if let Some(logfile) = args.logfile {
        command.arg("--logfile").arg(logfile);
    }
    if let Some(log_level) = args.log_level {
        command.arg("--log-level").arg(log_level.as_str());
    }
    if let Some(statefile) = args.statefile {
        command.arg("--statefile").arg(statefile);
    }
    if args.no_save_state {
        command.arg("--no-save-state");
    }
    if let Some(pidfile) = args.pidfile {
        command.arg("--pidfile").arg(pidfile);
    }
    command
        .spawn()
        .context("spawning the Windows watchman daemon")?;
    Ok(())
}

#[cfg(not(any(unix, windows)))]
pub fn spawn_background(args: Args) -> anyhow::Result<()> {
    run_foreground(args)
}

fn acquire_lock(args: &Args) -> anyhow::Result<Option<ProcessLock>> {
    if let Some(pidfile) = args.pidfile.as_ref() {
        let lock = ProcessLock::try_acquire(pidfile)?;
        return Ok(Some(lock));
    }
    Ok(None)
}

fn publish_pid(args: &Args, process_lock: Option<&ProcessLock>) -> anyhow::Result<()> {
    if args.pidfile.is_some() {
        if let Some(lock) = process_lock {
            lock.write_pid()?;
        }
    }
    Ok(())
}

#[cfg(unix)]
pub fn discovery_file_path() -> std::path::PathBuf {
    let base = runtime_dir();
    base.join(format!("watchman-{}.sockname", unsafe { libc::geteuid() }))
}

#[cfg(unix)]
pub fn default_socket_path() -> std::path::PathBuf {
    runtime_dir().join(format!("watchman-{}.sock", unsafe { libc::geteuid() }))
}

#[cfg(unix)]
fn runtime_dir() -> std::path::PathBuf {
    if let Some(path) = std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from) {
        return path.join("watchman");
    }

    std::env::temp_dir().join(format!("watchman-{}", unsafe { libc::geteuid() }))
}

#[cfg(unix)]
fn ensure_discovery_runtime_dir() -> anyhow::Result<DirectoryHandle> {
    let path = runtime_dir();
    ensure_runtime_directory(&path, Uid::effective())
        .with_context(|| format!("preparing discovery runtime directory {}", path.display()))
}

#[cfg(unix)]
pub fn read_discovery_socket_path() -> anyhow::Result<std::path::PathBuf> {
    let _runtime_dir = ensure_discovery_runtime_dir()?;
    let discovery_path = discovery_file_path();
    let path_cstr = std::ffi::CString::new(discovery_path.as_os_str().as_bytes())?;
    let fd = unsafe {
        libc::open(
            path_cstr.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if fd == -1 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("opening discovery file {}", discovery_path.display()));
    }
    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        anyhow::bail!(
            "watchman discovery file {} is not a regular file",
            discovery_path.display()
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        if metadata.uid() != unsafe { libc::geteuid() } {
            anyhow::bail!(
                "watchman discovery file {} is owned by uid {}, expected {}",
                discovery_path.display(),
                metadata.uid(),
                unsafe { libc::geteuid() }
            );
        }
        if metadata.mode() & 0o077 != 0 {
            anyhow::bail!(
                "watchman discovery file {} must not be accessible by group or others",
                discovery_path.display()
            );
        }
    }
    let mut contents = String::new();
    file.read_to_string(&mut contents)?;
    let sockname = contents.trim();
    if sockname.is_empty() {
        anyhow::bail!("watchman discovery file is empty");
    }
    Ok(std::path::PathBuf::from(sockname))
}

#[cfg(unix)]
struct SocketPermissions {
    access: SockAccess,
    directory: DirectoryHandle,
}

#[cfg(unix)]
fn prepare_socket_path(
    socket_path: &std::path::Path,
    access: SockAccess,
) -> anyhow::Result<SocketPermissions> {
    let directory_path = socket_path.parent().ok_or_else(|| {
        anyhow!(
            "socket path '{}' must include a parent directory",
            socket_path.display()
        )
    })?;

    let directory =
        ensure_runtime_directory(directory_path, Uid::effective()).with_context(|| {
            format!(
                "refusing to use socket directory {}",
                directory_path.display()
            )
        })?;

    apply_mode_to_directory(&directory, directory_mode(access)).with_context(|| {
        format!(
            "setting permissions on socket directory {}",
            directory.path().display()
        )
    })?;

    Ok(SocketPermissions { access, directory })
}

#[cfg(unix)]
fn configure_socket_file(
    socket_path: &std::path::Path,
    display_path: &std::path::Path,
    permissions: &SocketPermissions,
) -> anyhow::Result<()> {
    apply_mode(socket_path, socket_mode(permissions.access))
        .with_context(|| format!("setting permissions on socket {}", display_path.display()))?;
    validate_socket_with_display(socket_path, display_path, Uid::effective())
        .with_context(|| format!("validating owner-only socket {}", display_path.display()))
}

#[cfg(unix)]
fn serve(args: Args, startup_status: Option<&mut std::fs::File>) -> anyhow::Result<()> {
    signals::install_signal_handlers();
    logging::initialize(
        args.logfile.as_deref(),
        args.log_level.unwrap_or(logging::LogLevel::Err),
        args.verbose,
    )?;
    let owns_socket_path = !args.inetd;
    let config = Configuration::global().context("loading global watchman config")?;
    let access =
        owner_only_access(&config).context("validating owner-only runtime socket configuration")?;
    let socket_permissions = if owns_socket_path {
        Some(prepare_socket_path(&args.unix_listener_path, access)?)
    } else {
        None
    };
    let listener = if args.inetd {
        inherited_inetd_listener(&args.unix_listener_path)?
    } else {
        bind_owned_socket(
            &args.unix_listener_path,
            socket_permissions
                .as_ref()
                .expect("owned socket path should have prepared permissions"),
        )?
    };
    listener.set_nonblocking(true)?;
    let statefile = if args.no_save_state {
        None
    } else {
        args.statefile.clone()
    };
    let (state, warnings) = ProtocolState::restore_from_statefile(statefile)?;
    let state = Arc::new(Mutex::new(state));
    for warning in warnings {
        eprintln!("{warning}");
    }

    publish_discovery_socket_path(&args.unix_listener_path)?;
    if let Some(pipe) = startup_status {
        write_startup_status(pipe, Ok(()))?;
    }

    if std::env::var_os("WATCHMAN_RUST_EXIT_AFTER_BIND").is_some() {
        return Ok(());
    }

    let socket_path = args.unix_listener_path.clone();
    let pidfile_path = args.pidfile.clone();
    let sockname = args.unix_listener_path.display().to_string();

    loop {
        if signals::should_stop() {
            break;
        }
        let (stream, _) = match listener.accept() {
            Ok(result) => result,
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                let mut state = state.lock().unwrap_or_else(|err| err.into_inner());
                for error in state.poll_runtime_activity() {
                    eprintln!("{error}");
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
                continue;
            }
            Err(err) => return Err(err.into()),
        };
        stream.set_nonblocking(false)?;
        let state = Arc::clone(&state);
        let sockname = sockname.clone();
        thread::spawn(move || {
            let result = (|| -> anyhow::Result<()> {
                set_unix_stream_read_timeout(&stream, Some(std::time::Duration::from_millis(50)))?;
                handle_client(
                    stream,
                    state,
                    &sockname,
                    |stream, state, request_bytes, request| {
                        let should_proxy = {
                            let state = state.lock().unwrap_or_else(|err| err.into_inner());
                            state.should_proxy_saved_state_subscription(request)
                        };
                        if !should_proxy {
                            return Ok(false);
                        }
                        let delegated = {
                            let state = state.lock().unwrap_or_else(|err| err.into_inner());
                            state.open_cpp_delegate_stream()?
                        };
                        let Some(mut delegated) = delegated else {
                            return Ok(false);
                        };
                        delegated.write_all(request_bytes)?;
                        proxy_connection(stream.try_clone()?, delegated)?;
                        Ok(true)
                    },
                )
            })();
            if let Err(err) = result {
                eprintln!("{err}");
            }
        });
    }

    state
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .persist_and_sync()?;
    drop(listener);
    cleanup_runtime_artifacts(&socket_path, pidfile_path.as_deref(), owns_socket_path);
    Ok(())
}

#[cfg(windows)]
fn serve(args: Args, _startup_status: Option<&mut std::fs::File>) -> anyhow::Result<()> {
    serve_named_pipe(args)
}

#[cfg(windows)]
fn serve_named_pipe(args: Args) -> anyhow::Result<()> {
    signals::install_signal_handlers();
    logging::initialize(
        args.logfile.as_deref(),
        args.log_level.unwrap_or(logging::LogLevel::Err),
        args.verbose,
    )?;
    let pipe_path = args
        .named_pipe_path
        .as_deref()
        .context("Windows daemon requires --named-pipe-path")?;
    let statefile = if args.no_save_state {
        None
    } else {
        args.statefile.clone()
    };
    let (state, warnings) = ProtocolState::restore_from_statefile(statefile)?;
    let state = Arc::new(Mutex::new(state));
    for warning in warnings {
        eprintln!("{warning}");
    }

    let mut pipe = NamedPipeServer::create(pipe_path)
        .with_context(|| format!("creating named pipe {}", pipe_path.display()))?;
    if std::env::var_os("WATCHMAN_RUST_EXIT_AFTER_BIND").is_some() {
        return Ok(());
    }

    let sockname = pipe_path.display().to_string();
    loop {
        if signals::should_stop() {
            break;
        }
        if !pipe.poll_connect()? {
            std::thread::sleep(std::time::Duration::from_millis(25));
            continue;
        }

        let stream = pipe.into_file();
        // A named-pipe instance accepts only one client. Create the replacement before
        // dispatching this client so another client can connect while it is being served.
        pipe = NamedPipeServer::create(pipe_path)
            .with_context(|| format!("creating named pipe {}", pipe_path.display()))?;
        let state = Arc::clone(&state);
        let sockname = sockname.clone();
        thread::spawn(move || {
            if let Err(err) =
                handle_client(stream, state, &sockname, |_stream, _state, _, _| Ok(false))
            {
                eprintln!("{err}");
            }
        });
    }

    state
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .persist_and_sync()?;
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn serve(_args: Args, _startup_status: Option<&mut std::fs::File>) -> anyhow::Result<()> {
    anyhow::bail!("watchman-rs daemon does not support this platform")
}

#[cfg(unix)]
fn validate_socket_directory(socket_path: &std::path::Path) -> anyhow::Result<DirectoryHandle> {
    let directory_path = socket_path.parent().ok_or_else(|| {
        anyhow!(
            "socket path '{}' must include a parent directory",
            socket_path.display()
        )
    })?;
    let directory = DirectoryHandle::open(directory_path).with_context(|| {
        format!(
            "refusing to use socket directory {}",
            directory_path.display()
        )
    })?;
    validate_directory_handle(&directory, Uid::effective()).with_context(|| {
        format!(
            "refusing to use socket directory {}",
            directory_path.display()
        )
    })?;
    Ok(directory)
}

#[cfg(unix)]
fn validate_existing_socket_path(
    socket_path: &std::path::Path,
    display_path: &std::path::Path,
) -> anyhow::Result<()> {
    match std::fs::symlink_metadata(socket_path) {
        Ok(_) => validate_socket_with_display(socket_path, display_path, Uid::effective())
            .with_context(|| {
                format!(
                    "refusing to replace insecure socket {}",
                    display_path.display()
                )
            }),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => {
            Err(err).with_context(|| format!("checking existing socket {}", display_path.display()))
        }
    }
}

#[cfg(unix)]
fn validate_inherited_listener_path(
    listener: &UnixListener,
    socket_path: &std::path::Path,
) -> anyhow::Result<()> {
    let bound_path = listener
        .local_addr()
        .context("reading inherited listener address")?
        .as_pathname()
        .map(std::path::Path::to_path_buf);
    match bound_path {
        Some(bound_path) if bound_path == socket_path => {}
        Some(bound_path) => anyhow::bail!(
            "configured socket path {} does not match inherited listener path {}",
            socket_path.display(),
            bound_path.display()
        ),
        None => anyhow::bail!(
            "inherited listener has no filesystem socket path; expected {}",
            socket_path.display()
        ),
    }

    let directory = validate_socket_directory(socket_path)?;
    let socket_name = socket_path.file_name().ok_or_else(|| {
        anyhow!(
            "socket path '{}' must include a file name",
            socket_path.display()
        )
    })?;
    let socket_name = std::path::Path::new(socket_name);
    let directory_stat = directory
        .stat_entry(socket_name)
        .with_context(|| format!("checking inherited socket {}", socket_path.display()))?;
    let socket_mode = directory_stat.st_mode as u32;
    if socket_mode & libc::S_IFMT != libc::S_IFSOCK {
        anyhow::bail!(
            "configured socket path {} is not a Unix socket",
            socket_path.display()
        );
    }

    let path_metadata = std::fs::symlink_metadata(socket_path)
        .with_context(|| format!("checking inherited socket {}", socket_path.display()))?;
    if path_metadata.dev() != directory_stat.st_dev as u64
        || path_metadata.ino() != directory_stat.st_ino as u64
    {
        anyhow::bail!(
            "configured socket path {} changed while validating the inherited listener",
            socket_path.display()
        );
    }

    // Linux gives a bound Unix socket FD a synthetic sockfs device/inode, so it
    // cannot be numerically compared with the pathname's filesystem entry. The
    // FD's bound address proves the association; the directory-relative stat
    // and path stat prove that the configured name resolves to one stable entry.
    Ok(())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn bind_owned_socket(
    socket_path: &std::path::Path,
    permissions: &SocketPermissions,
) -> anyhow::Result<UnixListener> {
    let socket_name = socket_path.file_name().ok_or_else(|| {
        anyhow!(
            "socket path '{}' must include a file name",
            socket_path.display()
        )
    })?;
    let socket_name = std::path::Path::new(socket_name);
    let bind_path = descriptor_relative_socket_path(
        permissions.directory.as_raw_fd(),
        socket_path,
        socket_name,
    );

    // Unix has no bindat(2). Resolve the bind path through the open, validated
    // directory descriptor so an untrusted user cannot redirect it between the
    // validation, unlink, and bind operations. The remaining unlink-to-bind
    // interval is fail-closed: group/other users cannot create a replacement,
    // while the trusted owner racing itself can only make bind fail with
    // address-in-use.
    replace_owned_socket(&bind_path, socket_name, socket_path, permissions)
}

#[cfg(target_os = "macos")]
fn bind_owned_socket(
    socket_path: &std::path::Path,
    permissions: &SocketPermissions,
) -> anyhow::Result<UnixListener> {
    let socket_name = socket_path.file_name().ok_or_else(|| {
        anyhow!(
            "socket path '{}' must include a file name",
            socket_path.display()
        )
    })?;
    let socket_name = std::path::Path::new(socket_name);
    let current_directory = DirectoryHandle::open(std::path::Path::new("."))
        .context("opening current directory before binding socket")?;
    if unsafe { libc::fchdir(permissions.directory.as_raw_fd()) } == -1 {
        return Err(std::io::Error::last_os_error())
            .context("entering validated socket directory before binding socket");
    }

    // macOS does not guarantee that /dev/fd/<dirfd>/<name> is traversable.
    // Unix has no bindat(2), so bind the basename while the validated directory
    // is the working directory, then restore it before returning on every path.
    // The remaining unlink-to-bind interval is fail-closed: group/other users
    // cannot create a replacement, while the trusted owner racing itself can
    // only make bind fail with address-in-use.
    let result = replace_owned_socket(socket_name, socket_name, socket_path, permissions);
    let restore_result = unsafe { libc::fchdir(current_directory.as_raw_fd()) };
    if restore_result == -1 {
        return Err(std::io::Error::last_os_error())
            .context("restoring current directory after binding socket");
    }
    result
}

#[cfg(unix)]
fn replace_owned_socket(
    bind_path: &std::path::Path,
    socket_name: &std::path::Path,
    display_path: &std::path::Path,
    permissions: &SocketPermissions,
) -> anyhow::Result<UnixListener> {
    validate_existing_socket_path(bind_path, display_path)?;
    match permissions.directory.remove_entry(socket_name) {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err)
                .with_context(|| format!("removing existing socket {}", display_path.display()));
        }
    }

    let listener = UnixListener::bind(bind_path)
        .with_context(|| format!("binding socket {}", display_path.display()))?;
    configure_socket_file(bind_path, display_path, permissions)?;
    Ok(listener)
}

#[cfg(target_os = "linux")]
fn descriptor_relative_socket_path(
    directory_fd: std::os::fd::RawFd,
    _socket_path: &std::path::Path,
    socket_name: &std::path::Path,
) -> std::path::PathBuf {
    std::path::PathBuf::from("/proc/self/fd")
        .join(directory_fd.to_string())
        .join(socket_name)
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn descriptor_relative_socket_path(
    _directory_fd: std::os::fd::RawFd,
    socket_path: &std::path::Path,
    _socket_name: &std::path::Path,
) -> std::path::PathBuf {
    socket_path.to_path_buf()
}

#[cfg(unix)]
fn inherited_inetd_listener(socket_path: &std::path::Path) -> anyhow::Result<UnixListener> {
    let fd = unsafe { libc::dup(libc::STDIN_FILENO) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).context("failed to dup inetd listener fd");
    }
    let listener = unsafe { UnixListener::from_raw_fd(fd) };
    validate_socket_fd(listener.as_raw_fd(), socket_path, Uid::effective()).with_context(|| {
        format!(
            "refusing to use inherited listener for socket {}",
            socket_path.display()
        )
    })?;
    validate_inherited_listener_path(&listener, socket_path)?;
    Ok(listener)
}

#[cfg(unix)]
fn startup_status_pipe() -> anyhow::Result<(std::fs::File, std::fs::File)> {
    let mut fds = [0; 2];
    unsafe {
        if libc::pipe(fds.as_mut_ptr()) != 0 {
            return Err(std::io::Error::last_os_error()).context("pipe failed");
        }
        Ok((
            std::fs::File::from_raw_fd(fds[0]),
            std::fs::File::from_raw_fd(fds[1]),
        ))
    }
}

#[cfg(unix)]
fn write_startup_status(
    pipe: &mut std::fs::File,
    result: anyhow::Result<()>,
) -> anyhow::Result<()> {
    match result {
        Ok(()) => pipe.write_all(b"ok\n")?,
        Err(err) => pipe.write_all(format!("err:{err}\n").as_bytes())?,
    }
    pipe.flush()?;
    Ok(())
}

#[cfg(unix)]
fn wait_for_startup_status(pipe: &mut std::fs::File, child_pid: libc::pid_t) -> anyhow::Result<()> {
    let mut status = String::new();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(pipe), &mut status)?;
    unsafe {
        let _ = libc::waitpid(child_pid, std::ptr::null_mut(), 0);
    }
    match status.trim() {
        "ok" => Ok(()),
        "" => Err(anyhow!(
            "background daemon exited before reporting startup status"
        )),
        message => {
            if let Some(err) = message.strip_prefix("err:") {
                Err(anyhow!(err.to_string()))
            } else {
                Err(anyhow!(format!("unexpected startup status: {message}")))
            }
        }
    }
}

#[cfg(unix)]
fn publish_discovery_socket_path(socket_path: &std::path::Path) -> anyhow::Result<()> {
    let runtime_dir = ensure_discovery_runtime_dir()?;
    let discovery_path = discovery_file_path();
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let temp_path = runtime_dir.path().join(format!(
        ".watchman-{}-{nonce}.sockname.tmp",
        std::process::id()
    ));
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&temp_path)
        .with_context(|| format!("creating discovery temp file {}", temp_path.display()))?;
    let result = (|| -> anyhow::Result<()> {
        file.write_all(format!("{}\n", socket_path.display()).as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&temp_path, &discovery_path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
    result?;
    Ok(())
}

fn handle_client<S, P>(
    mut stream: S,
    state: Arc<Mutex<ProtocolState>>,
    sockname: &str,
    mut proxy_request: P,
) -> anyhow::Result<()>
where
    S: Read + Write,
    P: FnMut(
        &mut S,
        &Arc<Mutex<ProtocolState>>,
        &[u8],
        &[serde_json::Value],
    ) -> anyhow::Result<bool>,
{
    let session_id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
    let _cleanup = SessionCleanup {
        state: Arc::clone(&state),
        session_id,
    };
    let mut session = ClientSession::default();
    let mut session_encoding = Encoding::Json;
    let mut pending = Vec::new();
    loop {
        if signals::should_stop() {
            break;
        }
        let buf = match read_request(&mut stream, &mut pending)? {
            ReadRequestResult::Request(buf) => buf,
            ReadRequestResult::Idle => {
                let overloaded = {
                    let mut state = state.lock().unwrap_or_else(|err| err.into_inner());
                    for error in state.poll_runtime_activity() {
                        eprintln!("{error}");
                    }
                    state.drain_daemon_session_unilateral(session_id, &mut session)
                };
                if overloaded {
                    break;
                }
                for envelope in session.poll_unilateral() {
                    write_envelope(&mut stream, session_encoding, &envelope)?;
                }
                continue;
            }
            ReadRequestResult::Closed => break,
        };
        // hint: Logic changed on both sides. Requires understanding intent of each change.
        let (encoding, request) = match decode_and_validate_request(&buf) {
            Ok(decoded) => decoded,
            Err((encoding, envelope)) => {
                // ponytail: C++ closes without response for malformed BSER; just close for BSER.
                if !matches!(encoding, Encoding::BserV1 | Encoding::BserV2) {
                    write_envelope(&mut stream, encoding, &envelope)?;
                }
                break;
            }
        };
        session_encoding = encoding;
        if proxy_request(&mut stream, &state, &buf, &request)? {
            break;
        }
        let response = {
            let mut state = state.lock().unwrap_or_else(|err| err.into_inner());
            let response = state.handle_request_for_session(&mut session, &request, sockname);
            state.reconcile_daemon_session_subscriptions(session_id, &mut session);
            response
        };
        let envelopes = response.envelopes();
        for envelope in envelopes {
            write_envelope(&mut stream, encoding, &envelope)?;
        }
        let overloaded = {
            let mut state = state.lock().unwrap_or_else(|err| err.into_inner());
            for error in state.poll_runtime_activity() {
                eprintln!("{error}");
            }
            state.drain_daemon_session_unilateral(session_id, &mut session)
        };
        if overloaded {
            break;
        }
        for envelope in session.poll_unilateral() {
            write_envelope(&mut stream, encoding, &envelope)?;
        }
    }
    Ok(())
}

fn read_request(
    stream: &mut impl Read,
    pending: &mut Vec<u8>,
) -> anyhow::Result<ReadRequestResult> {
    loop {
        if let Some(request_len) = try_split_request(pending)? {
            let request = pending.drain(..request_len).collect();
            return Ok(ReadRequestResult::Request(request));
        }

        let mut chunk = [0; 4096];
        let read_len = MAX_REQUEST_FRAME_BYTES
            .checked_sub(pending.len())
            .ok_or_else(|| anyhow!("request frame exceeds maximum size"))?
            .min(chunk.len());
        if read_len == 0 {
            return Err(anyhow!("request frame exceeds maximum size"));
        }
        match stream.read(&mut chunk[..read_len]) {
            Ok(0) if pending.is_empty() => return Ok(ReadRequestResult::Closed),
            Ok(0) => return Err(anyhow!("client disconnected mid-request")),
            Ok(n) => pending.extend_from_slice(&chunk[..n]),
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if pending.is_empty() {
                    return Ok(ReadRequestResult::Idle);
                }
                continue;
            }
            Err(err) => return Err(err.into()),
        }
    }
}

#[cfg(unix)]
fn proxy_connection(client: UnixStream, delegated: UnixStream) -> anyhow::Result<()> {
    set_unix_stream_read_timeout(&client, Some(PROXY_IO_TIMEOUT))?;
    set_unix_stream_write_timeout(&client, Some(PROXY_IO_TIMEOUT))?;
    set_unix_stream_read_timeout(&delegated, Some(PROXY_IO_TIMEOUT))?;
    set_unix_stream_write_timeout(&delegated, Some(PROXY_IO_TIMEOUT))?;
    client.set_nonblocking(true)?;
    delegated.set_nonblocking(true)?;

    let mut client_reader = client.try_clone()?;
    let mut client_writer = client;
    let mut delegated_reader = delegated.try_clone()?;
    let mut delegated_writer = delegated;
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

    let bridge_done = std::sync::Arc::clone(&done);
    let bridge = thread::spawn(move || -> std::io::Result<()> {
        let result = proxy_stream(&mut delegated_reader, &mut client_writer, &bridge_done);
        bridge_done.store(true, Ordering::Relaxed);
        let _ = delegated_reader.shutdown(std::net::Shutdown::Both);
        let _ = client_writer.shutdown(std::net::Shutdown::Both);
        result
    });
    let result = proxy_stream(&mut client_reader, &mut delegated_writer, &done);
    done.store(true, Ordering::Relaxed);
    let _ = client_reader.shutdown(std::net::Shutdown::Both);
    let _ = delegated_writer.shutdown(std::net::Shutdown::Both);
    bridge
        .join()
        .map_err(|_| anyhow::anyhow!("delegate proxy thread panicked"))??;
    result?;
    Ok(())
}

#[cfg(unix)]
fn is_graceful_proxy_disconnect(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::BrokenPipe
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::UnexpectedEof
            | ErrorKind::NotConnected
    )
}

#[cfg(unix)]
fn proxy_stream(
    reader: &mut UnixStream,
    writer: &mut UnixStream,
    done: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> std::io::Result<()> {
    let mut buffer = [0; 4096];
    loop {
        if signals::should_stop() || done.load(Ordering::Relaxed) {
            return Ok(());
        }
        match reader.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(read) => write_proxy_chunk(writer, &buffer[..read], done)?,
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                std::thread::sleep(std::time::Duration::from_millis(10));
                continue;
            }
            Err(err) if is_graceful_proxy_disconnect(&err) => return Ok(()),
            Err(_err) if done.load(Ordering::Relaxed) => return Ok(()),
            Err(err) => return Err(err),
        }
    }
}

#[cfg(unix)]
fn write_proxy_chunk(
    writer: &mut UnixStream,
    mut buffer: &[u8],
    done: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> std::io::Result<()> {
    while !buffer.is_empty() {
        if signals::should_stop() || done.load(Ordering::Relaxed) {
            return Ok(());
        }
        match writer.write(buffer) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    ErrorKind::WriteZero,
                    "delegate proxy write returned zero bytes",
                ));
            }
            Ok(written) => buffer = &buffer[written..],
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                std::thread::sleep(std::time::Duration::from_millis(10));
                continue;
            }
            Err(err) if is_graceful_proxy_disconnect(&err) => return Ok(()),
            Err(_err) if done.load(Ordering::Relaxed) => return Ok(()),
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

// hint: Structural and logic conflict. Both design and behavior differ.
fn decode_request(data: &[u8]) -> Result<(Encoding, serde_json::Value), DecodeRequestError> {
    if data.starts_with(&[0, 1]) {
        let normalized = normalize_bser_request(data).map_err(DecodeRequestError::Decode)?;
        let value = decode_bser_value(&normalized).map_err(DecodeRequestError::Decode)?;
        return validate_request_value(Encoding::BserV1, value);
    }
    if data.starts_with(&[0, 2]) {
        let value = decode_bser_value(data).map_err(DecodeRequestError::Decode)?;
        return validate_request_value(Encoding::BserV2, value);
    }
    let text = std::str::from_utf8(data)
        .map_err(anyhow::Error::from)
        .map_err(DecodeRequestError::Decode)?
        .trim();
    let value = serde_json::from_str(text)
        .map_err(anyhow::Error::from)
        .map_err(DecodeRequestError::Decode)?;
    validate_request_value(Encoding::Json, value)
}

fn response_encoding_for_request_bytes(data: &[u8]) -> Encoding {
    match data.get(..2) {
        Some([0, 1]) => Encoding::BserV1,
        Some([0, 2]) => Encoding::BserV2,
        _ => Encoding::Json,
    }
}

fn malformed_request_error(data: &[u8], err: &DecodeRequestError) -> serde_json::Value {
    if let DecodeRequestError::Validation { message } = err {
        return command_error_response(message);
    }

    let DecodeRequestError::Decode(err) = err else {
        unreachable!();
    };
    malformed_request_decode_error(data, err)
}

fn malformed_request_decode_error(data: &[u8], err: &anyhow::Error) -> serde_json::Value {
    let message = match response_encoding_for_request_bytes(data) {
        Encoding::Json => malformed_json_error_message(data, err),
        Encoding::BserV1 | Encoding::BserV2 => malformed_bser_error_message(err),
    };
    json!({
        "version": crate::PACKAGE_VERSION,
        "error": message,
    })
}

fn malformed_bser_error_message(err: &anyhow::Error) -> String {
    if let Some(bser_err) = err
        .chain()
        .find_map(|cause| cause.downcast_ref::<serde_bser::Error>())
    {
        match bser_err {
            serde_bser::Error::DeInvalidStartByte { byte, .. } => {
                return format!(
                    "invalid json at position 0: invalid bser encoding type: {byte:02x}"
                );
            }
            serde_bser::Error::DeEof { expected, read } => {
                return format!(
                    "invalid json at position {read}: unexpected EOF at {read}: expected {} remaining but total document is {expected}",
                    expected.saturating_sub(*read)
                );
            }
            _ => {}
        }
    }
    format!("invalid json at position 0: {err}")
}

fn malformed_json_error_message(data: &[u8], err: &anyhow::Error) -> String {
    if let Some(json_err) = err
        .chain()
        .find_map(|cause| cause.downcast_ref::<serde_json::Error>())
    {
        let input = std::str::from_utf8(data).unwrap_or_default();
        let position = json_error_position(input, json_err);
        let rendered = json_err.to_string();
        let reason = rendered.split(" at line ").next().unwrap_or("invalid json");
        return format!("invalid json at position {position}: {reason}");
    }
    if let Some(utf8_err) = err
        .chain()
        .find_map(|cause| cause.downcast_ref::<std::str::Utf8Error>())
    {
        return format!(
            "invalid json at position {}: {}",
            utf8_err.valid_up_to(),
            utf8_err
        );
    }
    format!("invalid json at position 0: {err}")
}

fn json_error_position(input: &str, err: &serde_json::Error) -> usize {
    let line = err.line();
    let column = err.column();
    if line <= 1 {
        return column;
    }

    input
        .split_inclusive('\n')
        .take(line.saturating_sub(1))
        .map(str::len)
        .sum::<usize>()
        + column
}

fn decode_and_validate_request(
    data: &[u8],
) -> Result<(Encoding, Vec<serde_json::Value>), (Encoding, serde_json::Value)> {
    let (encoding, request) = match decode_request(data) {
        Ok(decoded) => decoded,
        Err(err) => {
            let encoding = response_encoding_for_request_bytes(data);
            return Err((encoding, malformed_request_error(data, &err)));
        }
    };

    match crate::protocol::parse_untyped_request(request) {
        Ok(request) => Ok((encoding, request)),
        Err(error) => Err((encoding, error)),
    }
}

fn decode_bser_value(data: &[u8]) -> anyhow::Result<serde_json::Value> {
    let request: serde_bser::value::Value = serde_bser::from_slice(data)?;
    bser_value_to_json(request)
}

fn validate_request_value(
    encoding: Encoding,
    value: serde_json::Value,
) -> Result<(Encoding, serde_json::Value), DecodeRequestError> {
    let serde_json::Value::Array(request) = &value else {
        return Ok((encoding, value));
    };
    if request.is_empty() {
        return Err(DecodeRequestError::Validation {
            message: "invalid command (expected an array with some elements!)".to_string(),
        });
    }
    if !request[0].is_string() {
        return Err(DecodeRequestError::Validation {
            message: "invalid command: expected element 0 to be the command name".to_string(),
        });
    }
    Ok((encoding, value))
}

fn bser_value_to_json(value: serde_bser::value::Value) -> anyhow::Result<serde_json::Value> {
    Ok(match value {
        serde_bser::value::Value::Array(values) => serde_json::Value::Array(
            values
                .into_iter()
                .map(bser_value_to_json)
                .collect::<anyhow::Result<Vec<_>>>()?,
        ),
        serde_bser::value::Value::Object(entries) => serde_json::Value::Object(
            entries
                .into_iter()
                .map(|(key, value)| Ok((key, bser_value_to_json(value)?)))
                .collect::<anyhow::Result<serde_json::Map<String, serde_json::Value>>>()?,
        ),
        serde_bser::value::Value::ByteString(bytes) => serde_json::Value::String(bytes.try_into()?),
        serde_bser::value::Value::Integer(number) => serde_json::Value::Number(number.into()),
        serde_bser::value::Value::Real(number) => serde_json::Number::from_f64(number)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        serde_bser::value::Value::Bool(value) => serde_json::Value::Bool(value),
        serde_bser::value::Value::Null => serde_json::Value::Null,
        serde_bser::value::Value::Utf8String(text) => serde_json::Value::String(text),
    })
}

fn try_split_request(buffer: &[u8]) -> anyhow::Result<Option<usize>> {
    let Some(first) = buffer.first() else {
        return Ok(None);
    };
    if *first == 0 {
        return parse_bser_request_len(buffer);
    }
    let Some(newline) = buffer.iter().position(|byte| *byte == b'\n') else {
        if buffer.len() >= MAX_REQUEST_FRAME_BYTES {
            return Err(anyhow!("request frame exceeds maximum size"));
        }
        return Ok(None);
    };
    let request_len = newline + 1;
    if request_len > MAX_REQUEST_FRAME_BYTES {
        return Err(anyhow!("request frame exceeds maximum size"));
    }
    Ok(Some(request_len))
}

fn parse_bser_request_len(buffer: &[u8]) -> anyhow::Result<Option<usize>> {
    if buffer.len() < 2 {
        return Ok(None);
    }
    let len_offset = match &buffer[..2] {
        [0, 1] => 2,
        [0, 2] => 6,
        magic => return Err(anyhow!("invalid BSER header: {magic:?}")),
    };
    let Some((payload_len, payload_offset)) = parse_bser_int(buffer, len_offset)? else {
        return Ok(None);
    };
    if payload_len < 0 {
        return Err(anyhow!(
            "invalid negative BSER payload length: {payload_len}"
        ));
    }
    let payload_len = usize::try_from(payload_len)
        .map_err(|_| anyhow!("invalid BSER payload length overflow"))?;
    let total_len = payload_offset
        .checked_add(payload_len)
        .ok_or_else(|| anyhow!("invalid BSER payload length overflow"))?;
    if total_len > MAX_REQUEST_FRAME_BYTES {
        return Err(anyhow!("request frame exceeds maximum size"));
    }
    if buffer.len() < total_len {
        return Ok(None);
    }
    Ok(Some(total_len))
}

fn parse_bser_int(buffer: &[u8], offset: usize) -> anyhow::Result<Option<(i64, usize)>> {
    let Some(opcode) = buffer.get(offset).copied() else {
        return Ok(None);
    };
    match opcode {
        BSER_INT8 => {
            let Some(value) = buffer.get(offset + 1).copied() else {
                return Ok(None);
            };
            Ok(Some((i8::from_le_bytes([value]) as i64, offset + 2)))
        }
        BSER_INT16 => {
            let end = offset + 3;
            let Some(bytes) = buffer.get(offset + 1..end) else {
                return Ok(None);
            };
            Ok(Some((
                i16::from_le_bytes(bytes.try_into().unwrap()) as i64,
                end,
            )))
        }
        BSER_INT32 => {
            let end = offset + 5;
            let Some(bytes) = buffer.get(offset + 1..end) else {
                return Ok(None);
            };
            Ok(Some((
                i32::from_le_bytes(bytes.try_into().unwrap()) as i64,
                end,
            )))
        }
        BSER_INT64 => {
            let end = offset + 9;
            let Some(bytes) = buffer.get(offset + 1..end) else {
                return Ok(None);
            };
            Ok(Some((i64::from_le_bytes(bytes.try_into().unwrap()), end)))
        }
        _ => Err(anyhow!("invalid BSER int opcode: {opcode:#x}")),
    }
}

fn normalize_bser_request(data: &[u8]) -> anyhow::Result<Vec<u8>> {
    match data.get(..2) {
        Some([0, 1]) => {
            let mut normalized = Vec::with_capacity(data.len() + 4);
            normalized.extend_from_slice(&[0, 2, 0, 0, 0, 0]);
            normalized.extend_from_slice(&data[2..]);
            Ok(normalized)
        }
        Some([0, 2]) => Ok(data.to_vec()),
        Some(magic) => Err(anyhow!("invalid BSER header: {magic:?}")),
        None => Err(anyhow!("empty BSER request")),
    }
}

#[cfg(unix)]
fn detach_stdio_to_dev_null(keep_stderr: bool) -> anyhow::Result<()> {
    let dev_null = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/null")?;
    let fd = dev_null.as_raw_fd();
    unsafe {
        if libc::dup2(fd, libc::STDIN_FILENO) == -1 || libc::dup2(fd, libc::STDOUT_FILENO) == -1 {
            return Err(std::io::Error::last_os_error()).context("failed to detach stdio");
        }
        if !keep_stderr && libc::dup2(fd, libc::STDERR_FILENO) == -1 {
            return Err(std::io::Error::last_os_error()).context("failed to detach stdio");
        }
    }
    Ok(())
}

fn write_envelope(
    stream: &mut impl Write,
    encoding: Encoding,
    envelope: &serde_json::Value,
) -> anyhow::Result<()> {
    match encoding {
        Encoding::Json => {
            let mut text = serde_json::to_vec(envelope)?;
            text.push(b'\n');
            stream.write_all(&text)?;
        }
        Encoding::BserV1 => {
            let bytes = serde_bser::serialize_v1(Vec::new(), envelope)?;
            stream.write_all(&bytes)?;
        }
        Encoding::BserV2 => {
            let bytes = serde_bser::ser::serialize(Vec::new(), envelope)?;
            stream.write_all(&bytes)?;
        }
    }
    Ok(())
}

fn command_error_response(message: &str) -> serde_json::Value {
    json!({
        "version": crate::PACKAGE_VERSION,
        "error": format!("watchman::CommandValidationError: failed to validate command: {message}")
    })
}

#[derive(Debug)]
enum DecodeRequestError {
    Validation { message: String },
    Decode(anyhow::Error),
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

    use std::io::{Cursor, Error, ErrorKind, Read};
    #[cfg(unix)]
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    #[cfg(unix)]
    use std::os::unix::net::UnixStream;
    #[cfg(unix)]
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};
    #[cfg(unix)]
    use std::time::Duration;

    use super::{
        Encoding, SessionCleanup, SocketPermissions, bser_value_to_json, configure_socket_file,
        decode_and_validate_request, decode_request, malformed_request_error,
        normalize_bser_request, parse_bser_request_len, proxy_connection, read_request,
        try_split_request, write_envelope,
    };
    use crate::protocol::ProtocolState;
    use crate::session::ClientSession;
    #[cfg(unix)]
    use crate::socket_perms::{DirectoryHandle, SockAccess};
    use serde_json::json;

    #[test]
    fn splits_json_requests_on_newline() {
        assert_eq!(try_split_request(b"[\"get-pid\"]\nrest").unwrap(), Some(12));
    }

    #[test]
    fn waits_for_complete_bser_v1_frame() {
        let request = [json!("version"), json!({"required": ["bser-v2"]})];
        let mut frame = serde_bser::serialize_v1(Vec::new(), &request).unwrap();
        let truncated = frame.split_off(frame.len() - 1);

        assert_eq!(try_split_request(&frame).unwrap(), None);

        frame.extend_from_slice(&truncated);
        assert_eq!(try_split_request(&frame).unwrap(), Some(frame.len()));
    }

    #[test]
    fn decodes_bser_v1_requests_after_normalization() {
        let request = [json!("version"), json!({"required": ["bser-v2"]})];
        let frame = serde_bser::serialize_v1(Vec::new(), &request).unwrap();

        let (encoding, decoded) = decode_request(&frame).unwrap();

        assert!(matches!(encoding, super::Encoding::BserV1));
        assert_eq!(decoded, json!(request));
    }

    #[test]
    fn rejects_non_array_json_requests_with_upstream_validation_message() {
        let (encoding, response) =
            decode_and_validate_request(br#"{"command":"version"}"#).unwrap_err();

        assert!(matches!(encoding, Encoding::Json));
        assert_eq!(
            response["error"],
            "watchman::CommandValidationError: failed to validate command: invalid command (expected an array with some elements!)"
        );
    }

    #[test]
    fn rejects_empty_array_requests_with_upstream_validation_message() {
        let err = decode_request(br#"[]"#).unwrap_err();

        match err {
            super::DecodeRequestError::Validation { message } => {
                assert_eq!(
                    message,
                    "invalid command (expected an array with some elements!)"
                );
            }
            super::DecodeRequestError::Decode(err) => {
                panic!("expected validation error, got decode error: {err}")
            }
        }
    }

    #[test]
    fn rejects_non_string_command_name_with_upstream_validation_message() {
        let err = decode_request(br#"[1, "version"]"#).unwrap_err();

        match err {
            super::DecodeRequestError::Validation { message } => {
                assert_eq!(
                    message,
                    "invalid command: expected element 0 to be the command name"
                );
            }
            super::DecodeRequestError::Decode(err) => {
                panic!("expected validation error, got decode error: {err}")
            }
        }
    }

    #[test]
    fn rejects_non_array_bser_v1_requests_with_upstream_validation_message() {
        let frame = serde_bser::serialize_v1(Vec::new(), json!({"command":"version"})).unwrap();
        let (encoding, response) = decode_and_validate_request(&frame).unwrap_err();

        assert!(matches!(encoding, Encoding::BserV1));
        assert_eq!(
            response["error"],
            "watchman::CommandValidationError: failed to validate command: invalid command (expected an array with some elements!)"
        );
    }

    #[test]
    fn normalizing_v1_adds_v2_capability_header() {
        let frame = serde_bser::serialize_v1(Vec::new(), &[json!("get-pid")]).unwrap();
        let normalized = normalize_bser_request(&frame).unwrap();

        assert_eq!(&normalized[..6], &[0, 2, 0, 0, 0, 0]);
        assert_eq!(&normalized[6..], &frame[2..]);
    }

    #[test]
    fn parses_bser_lengths_as_little_endian() {
        let frame = [0, 2, 0, 0, 0, 0, super::BSER_INT32, 1, 0, 0, 0, b'x'];
        assert_eq!(parse_bser_request_len(&frame).unwrap(), Some(frame.len()));
    }

    #[test]
    fn accepts_exactly_maximum_sized_json_frame() {
        let mut frame = vec![b'x'; MAX_FRAME_BYTES - 1];
        frame.push(b'\n');

        assert_eq!(try_split_request(&frame).unwrap(), Some(frame.len()));
    }

    #[test]
    fn rejects_oversized_json_frame() {
        let mut frame = vec![b'x'; MAX_FRAME_BYTES];
        frame.push(b'\n');

        assert!(try_split_request(&frame).is_err());
    }

    #[test]
    fn accepts_exactly_maximum_sized_bser_v1_frame() {
        let mut frame = bser_frame_prefix(1, (MAX_FRAME_BYTES - 7) as i32);
        frame.resize(MAX_FRAME_BYTES, 0);

        assert_eq!(parse_bser_request_len(&frame).unwrap(), Some(frame.len()));
    }

    #[test]
    fn rejects_oversized_bser_v1_declaration() {
        let frame = bser_frame_prefix(1, (MAX_FRAME_BYTES - 7 + 1) as i32);

        assert!(parse_bser_request_len(&frame).is_err());
    }

    #[test]
    fn accepts_exactly_maximum_sized_bser_v2_frame() {
        let mut frame = bser_frame_prefix(2, (MAX_FRAME_BYTES - 11) as i32);
        frame.resize(MAX_FRAME_BYTES, 0);

        assert_eq!(parse_bser_request_len(&frame).unwrap(), Some(frame.len()));
    }

    #[test]
    fn rejects_oversized_bser_v2_declaration() {
        let frame = bser_frame_prefix(2, (MAX_FRAME_BYTES - 11 + 1) as i32);

        assert!(parse_bser_request_len(&frame).is_err());
    }

    #[test]
    fn rejects_malformed_bser_length_declaration() {
        let frame = [0, 2, 0, 0, 0, 0, 0xff];

        assert!(parse_bser_request_len(&frame).is_err());
    }

    #[test]
    fn rejects_overflowing_bser_length_declaration() {
        let mut frame = vec![0, 2, 0, 0, 0, 0, super::BSER_INT64];
        frame.extend_from_slice(&i64::MAX.to_le_bytes());

        assert!(parse_bser_request_len(&frame).is_err());
    }

    #[test]
    fn rejects_oversized_incomplete_bser_frame() {
        let frame = [
            0,
            2,
            0,
            0,
            0,
            0,
            super::BSER_INT64,
            0xff,
            0xff,
            0xff,
            0xff,
            0xff,
            0xff,
            0xff,
            0x7f,
        ];
        assert!(parse_bser_request_len(&frame).is_err());
    }

    fn bser_frame_prefix(version: u8, payload_len: i32) -> Vec<u8> {
        let mut frame = match version {
            1 => vec![0, 1, super::BSER_INT32],
            2 => vec![0, 2, 0, 0, 0, 0, super::BSER_INT32],
            _ => panic!("unsupported BSER version: {version}"),
        };
        frame.extend_from_slice(&payload_len.to_le_bytes());
        frame
    }

    #[test]
    fn read_request_distinguishes_clean_disconnect_from_idle_timeout() {
        let mut pending = Vec::new();
        let closed = read_request(&mut Cursor::new(Vec::<u8>::new()), &mut pending).unwrap();
        assert!(matches!(closed, super::ReadRequestResult::Closed));

        struct TimeoutReader;

        impl Read for TimeoutReader {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                Err(Error::new(ErrorKind::TimedOut, "timed out"))
            }
        }

        let idle = read_request(&mut TimeoutReader, &mut pending).unwrap();
        assert!(matches!(idle, super::ReadRequestResult::Idle));
    }

    #[test]
    fn writes_bser_v1_responses_with_v1_header() {
        let mut output = Vec::new();
        let expected = json!({"version": crate::PACKAGE_VERSION, "pid": 1});
        write_envelope(&mut output, Encoding::BserV1, &expected).unwrap();
        assert_eq!(&output[..3], &[0, 1, super::BSER_INT32]);

        let normalized = normalize_bser_request(&output).unwrap();
        let decoded: serde_bser::value::Value = serde_bser::from_slice(&normalized).unwrap();
        assert_eq!(bser_value_to_json(decoded).unwrap(), expected);
    }

    #[test]
    fn session_cleanup_clears_daemon_subscription_tracking_on_drop() {
        let root = std::env::temp_dir().join(format!(
            "watchman-daemon-cleanup-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

        let state = Arc::new(Mutex::new(ProtocolState::default()));
        let mut session = ClientSession::default();
        {
            let mut locked = state.lock().unwrap();
            let _ = locked.handle_request_for_session(
                &mut session,
                &[json!("watch-project"), json!(root)],
                "/tmp/sock",
            );
            let _ = locked.handle_request_for_session(
                &mut session,
                &[
                    json!("subscribe"),
                    json!(root),
                    json!("daemon_sub"),
                    json!({"fields": ["name"]}),
                ],
                "/tmp/sock",
            );
            locked.sync_daemon_session_subscriptions(1, &session);
            assert!(locked.has_daemon_subscription_root_for_test(&root));
        }

        let cleanup = SessionCleanup {
            state: Arc::clone(&state),
            session_id: 1,
        };
        drop(cleanup);

        assert!(
            !state
                .lock()
                .unwrap()
                .has_daemon_subscription_root_for_test(&root)
        );
    }

    #[test]
    fn session_cleanup_clears_daemon_asserted_states_on_drop() {
        let root = std::env::temp_dir().join(format!(
            "watchman-daemon-asserted-state-cleanup-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

        let state = Arc::new(Mutex::new(ProtocolState::default()));
        let mut session = ClientSession::default();
        {
            let mut locked = state.lock().unwrap();
            let _ = locked.handle_request_for_session(
                &mut session,
                &[json!("watch-project"), json!(root)],
                "/tmp/sock",
            );
            let entered = locked.handle_request_for_session(
                &mut session,
                &[json!("state-enter"), json!(root), json!({"name": "busy"})],
                "/tmp/sock",
            );
            assert_eq!(entered.envelopes()[0]["state-enter"], json!("busy"));
            locked.reconcile_daemon_session_subscriptions(1, &mut session);
            let asserted = locked.handle_request(
                &[json!("debug-get-asserted-states"), json!(root)],
                "/tmp/sock",
            );
            assert_eq!(asserted[0]["states"], json!(["busy", "busy"]));
        }

        let cleanup = SessionCleanup {
            state: Arc::clone(&state),
            session_id: 1,
        };
        drop(cleanup);

        let asserted = state.lock().unwrap().handle_request(
            &[json!("debug-get-asserted-states"), json!(root)],
            "/tmp/sock",
        );
        assert_eq!(asserted[0]["states"], json!([]));
    }

    #[cfg(unix)]
    #[test]
    fn proxy_connection_exits_when_one_side_closes() {
        crate::signals::reset_stop_state_for_test();
        let (client_handler, client_peer) = UnixStream::pair().unwrap();
        let (delegated_handler, delegated_peer) = UnixStream::pair().unwrap();
        let (tx, rx) = mpsc::channel();

        let thread = std::thread::spawn(move || {
            let result = proxy_connection(client_handler, delegated_handler);
            tx.send(result.map(|_| ())).unwrap();
        });

        drop(client_peer);
        let result = rx
            .recv_timeout(Duration::from_secs(1))
            .expect("proxy connection should exit after peer close");
        assert!(result.is_ok(), "{result:?}");

        drop(delegated_peer);
        thread.join().unwrap();
        crate::signals::reset_stop_state_for_test();
    }

    #[cfg(unix)]
    #[test]
    fn proxy_connection_exits_when_delegated_side_closes() {
        crate::signals::reset_stop_state_for_test();
        let (client_handler, client_peer) = UnixStream::pair().unwrap();
        let (delegated_handler, delegated_peer) = UnixStream::pair().unwrap();
        let (tx, rx) = mpsc::channel();

        let thread = std::thread::spawn(move || {
            let result = proxy_connection(client_handler, delegated_handler);
            tx.send(result.map(|_| ())).unwrap();
        });

        drop(delegated_peer);
        let result = rx
            .recv_timeout(Duration::from_secs(1))
            .expect("proxy connection should exit after delegated peer close");
        assert!(result.is_ok(), "{result:?}");

        drop(client_peer);
        thread.join().unwrap();
        crate::signals::reset_stop_state_for_test();
    }

    #[cfg(unix)]
    #[test]
    fn configure_socket_file_enforces_owner_only_permissions() {
        let socket_path = std::env::temp_dir().join(format!(
            "watchman-configure-socket-file-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_file(&socket_path);

        let listener = std::os::unix::net::UnixListener::bind(&socket_path).unwrap();
        std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o666)).unwrap();
        let permissions = SocketPermissions {
            access: SockAccess::default(),
            directory: DirectoryHandle::open(socket_path.parent().unwrap()).unwrap(),
        };

        configure_socket_file(&socket_path, &socket_path, &permissions)
            .expect("socket configuration should restore owner-only permissions");
        assert_eq!(
            std::fs::metadata(&socket_path).unwrap().mode() & 0o777,
            0o600
        );

        drop(listener);
        let _ = std::fs::remove_file(&socket_path);
    }

    #[test]
    fn decode_request_preserves_non_array_json_for_shape_validation() {
        let (encoding, decoded) = decode_request(br#"{"not":"an array"}"#).unwrap();

        assert!(matches!(encoding, super::Encoding::Json));
        let err = crate::protocol::parse_untyped_request(decoded).unwrap_err();
        assert_eq!(
            err["error"],
            "watchman::CommandValidationError: failed to validate command: invalid command (expected an array with some elements!)"
        );
    }

    #[test]
    fn malformed_request_error_uses_structured_json_shape() {
        let err = decode_request(br#"{"#).unwrap_err();
        let response = malformed_request_error(br#"{"#, &err);
        assert_eq!(response["version"], crate::PACKAGE_VERSION);
        assert_eq!(
            response["error"],
            "invalid json at position 1: EOF while parsing an object"
        );
    }

    #[test]
    fn decode_and_validate_request_returns_error_envelope_for_malformed_json() {
        let (encoding, response) = decode_and_validate_request(br#"{"#).unwrap_err();
        assert!(matches!(encoding, Encoding::Json));
        assert_eq!(response["version"], crate::PACKAGE_VERSION);
        assert_eq!(
            response["error"],
            "invalid json at position 1: EOF while parsing an object"
        );
    }

    #[test]
    fn decode_and_validate_request_returns_error_envelope_for_malformed_bser() {
        let bad_bser = [0, 2, 0, 0, 0, 0, super::BSER_INT8, 1, 0xff];
        let (encoding, response) = decode_and_validate_request(&bad_bser).unwrap_err();
        assert!(matches!(encoding, Encoding::BserV2));
        assert_eq!(response["version"], crate::PACKAGE_VERSION);
        assert_eq!(
            response["error"],
            "invalid json at position 0: invalid bser encoding type: ff"
        );
    }

    #[cfg(unix)]
    #[test]
    fn malformed_bser_v1_closes_without_response() {
        let response = daemon_response_bytes(&[0, 1, super::BSER_INT8, 1, 0xff]);
        assert!(
            response.is_empty(),
            "malformed BSER v1 should produce no response, got {} bytes",
            response.len()
        );
    }

    #[cfg(unix)]
    #[test]
    fn malformed_bser_v2_closes_without_response() {
        let response = daemon_response_bytes(&[0, 2, 0, 0, 0, 0, super::BSER_INT8, 1, 0xff]);
        assert!(
            response.is_empty(),
            "malformed BSER v2 should produce no response, got {} bytes",
            response.len()
        );
    }

    #[cfg(unix)]
    fn daemon_response_bytes(request: &[u8]) -> Vec<u8> {
        let mut output = Vec::new();
        let (encoding, envelope) = match decode_and_validate_request(request) {
            Ok((encoding, request)) => {
                let mut state = ProtocolState::default();
                let envelope = state
                    .handle_request(&request, "/tmp/sock")
                    .into_iter()
                    .next()
                    .expect("request should produce a response");
                (encoding, envelope)
            }
            Err((encoding, error)) => {
                // Malformed BSER: close without response (matches C++ behavior).
                if matches!(encoding, Encoding::BserV1 | Encoding::BserV2) {
                    return output;
                }
                (encoding, error)
            }
        };
        write_envelope(&mut output, encoding, &envelope).unwrap();
        output
    }
}

#[cfg(unix)]
pub(crate) fn cleanup_runtime_artifacts(
    socket_path: &std::path::Path,
    pidfile_path: Option<&std::path::Path>,
    remove_socket_path: bool,
) {
    if remove_socket_path {
        let _ = std::fs::remove_file(socket_path);
    }
    let discovery_path = discovery_file_path();
    if discovery_path.is_file() {
        if let Ok(published) = read_discovery_socket_path() {
            if published == socket_path {
                let _ = std::fs::remove_file(discovery_path);
            }
        }
    }
    if let Some(pidfile) = pidfile_path {
        let _ = std::fs::remove_file(pidfile);
    }
}
</file>

</files>

### Supplemental file: `crates/watchman/tests/cpp_smoketest.rs` (EXCERPT)

The ~16,000-line differential parity suite is not included in full. Below is (a) the
complete harness header and capability list, (b) a representative test case, and
(c) the complete list of scenario test names. Everything between the first and last
scenario tests follows the same `run_<name>_scenario` +
`assert_cpp_rust_scenario_matches` pattern and was omitted. Excerpt boundaries are
marked with `... [excerpt omitted] ...`.

```rust
/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(unix)]
#![recursion_limit = "256"]

use std::ffi::CString;
use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use futures::FutureExt;
use serde_json::json;
use watchman::CanonicalPath;
use watchman::Connector;
use watchman::SubscriptionData;
use watchman::Value as BserValue;
use watchman::fields::NameOnly;
use watchman::fs_detect::detect_filesystem_type;
use watchman::pdu::SubscribeRequest;

const SMOKE_CAPABILITIES: &[&str] = &[
    "bser-v2",
    "cmd-clock",
    "cmd-get-config",
    "cmd-get-pid",
    "cmd-get-sockname",
    "cmd-list-capabilities",
    "cmd-query",
    "cmd-shutdown-server",
    "cmd-trigger",
    "cmd-trigger-del",
    "cmd-trigger-list",
    "cmd-version",
    "cmd-watch-list",
    "cmd-watch-project",
];

async fn cpp_parity_test_lock() -> tokio::sync::MutexGuard<'static, ()> {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    LOCK.lock().await
}

fn parity_retry_attempts() -> usize {
    static VALUE: OnceLock<usize> = OnceLock::new();
    *VALUE.get_or_init(|| {
        std::env::var("WATCHMAN_PARITY_RETRY_ATTEMPTS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(2)
    })
}

fn parity_timeout_env(name: &str, default_secs: u64) -> Duration {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(default_secs))
}

fn parity_wait_timeout() -> Duration {
    static VALUE: OnceLock<Duration> = OnceLock::new();
    *VALUE.get_or_init(|| parity_timeout_env("WATCHMAN_PARITY_WAIT_TIMEOUT_SECS", 5))
}

fn parity_socket_response_timeout() -> Duration {
    static VALUE: OnceLock<Duration> = OnceLock::new();
    *VALUE.get_or_init(|| parity_timeout_env("WATCHMAN_PARITY_SOCKET_TIMEOUT_SECS", 15))
}

fn parity_shutdown_timeout() -> Duration {
    static VALUE: OnceLock<Duration> = OnceLock::new();
    *VALUE.get_or_init(|| parity_timeout_env("WATCHMAN_PARITY_SHUTDOWN_TIMEOUT_SECS", 3))
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_smoke_scenario() {
    let _guard = cpp_parity_test_lock().await;
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_smoke_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_smoke_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized smoke snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
// ... [excerpt omitted] ...
```

#### Complete list of scenario test names in `cpp_smoketest.rs` (parity evidence)

```text
cpp_and_rust_binaries_match_on_unknown_command_pretty_cli_scenario
cpp_and_rust_binaries_match_on_version_flag_scenario
cpp_and_rust_daemons_match_on_absolute_root_contract_scenario
cpp_and_rust_daemons_match_on_admin_debug_surface_scenario
cpp_and_rust_daemons_match_on_auth_drop_privs_scenario
cpp_and_rust_daemons_match_on_big_file_size_scenario
cpp_and_rust_daemons_match_on_big_query_payload_scenario
cpp_and_rust_daemons_match_on_capability_surface_scenario
cpp_and_rust_daemons_match_on_case_change_scenario
cpp_and_rust_daemons_match_on_cli_autospawn_scenario
cpp_and_rust_daemons_match_on_cli_request_scenario
cpp_and_rust_daemons_match_on_clock_surface_scenario
cpp_and_rust_daemons_match_on_daemon_lifecycle_scenario
cpp_and_rust_daemons_match_on_debug_subscription_poison_scenario
cpp_and_rust_daemons_match_on_dirname_depth_scenario
cpp_and_rust_daemons_match_on_empty_expression_deletion_scenario
cpp_and_rust_daemons_match_on_error_surface_scenario
cpp_and_rust_daemons_match_on_fields_contract_scenario
cpp_and_rust_daemons_match_on_find_command_scenario
cpp_and_rust_daemons_match_on_find_pcre_surface_scenario
cpp_and_rust_daemons_match_on_force_recrawl_recovery_scenario
cpp_and_rust_daemons_match_on_gc_age_out_scenario
cpp_and_rust_daemons_match_on_get_config_surface_scenario
cpp_and_rust_daemons_match_on_git_always_include_directories_scope_scenario
cpp_and_rust_daemons_match_on_glob_mutation_validation_scenario
cpp_and_rust_daemons_match_on_hg_scm_query_scenario
cpp_and_rust_daemons_match_on_hg_scm_state_notification_scenario
cpp_and_rust_daemons_match_on_hg_scm_subscription_scenario
cpp_and_rust_daemons_match_on_idle_reap_blocker_scenario
cpp_and_rust_daemons_match_on_idle_reap_reload_scenario
cpp_and_rust_daemons_match_on_ignore_behavior_scenario
cpp_and_rust_daemons_match_on_inetd_lifecycle_scenario
cpp_and_rust_daemons_match_on_info_surface_scenario
cpp_and_rust_daemons_match_on_invalid_watchmanconfig_scenario
cpp_and_rust_daemons_match_on_json_command_stdin_surface_scenario
cpp_and_rust_daemons_match_on_local_saved_state_config_validation_scenario
cpp_and_rust_daemons_match_on_log_session_surface_scenario
cpp_and_rust_daemons_match_on_log_validation_scenario
cpp_and_rust_daemons_match_on_named_cursor_contract_scenario
cpp_and_rust_daemons_match_on_no_save_state_restart_scenario
cpp_and_rust_daemons_match_on_path_churn_scenario
cpp_and_rust_daemons_match_on_permission_denied_scenario
cpp_and_rust_daemons_match_on_query_content_sha1hex_scenario
cpp_and_rust_daemons_match_on_query_debug_cookie_surface_scenario
cpp_and_rust_daemons_match_on_query_dedup_results_scenario
cpp_and_rust_daemons_match_on_query_exists_and_multislash_scenario
cpp_and_rust_daemons_match_on_query_glob_surface_scenario
cpp_and_rust_daemons_match_on_query_invalid_expression_scenario
cpp_and_rust_daemons_match_on_query_match_expression_scenario
cpp_and_rust_daemons_match_on_query_name_expression_scenario
cpp_and_rust_daemons_match_on_query_option_validation_scenario
cpp_and_rust_daemons_match_on_query_path_generator_scenario
cpp_and_rust_daemons_match_on_query_recrawl_warning_scenario
cpp_and_rust_daemons_match_on_query_semantics_scenario
cpp_and_rust_daemons_match_on_query_suffix_generator_scenario
cpp_and_rust_daemons_match_on_remove_flow_scenario
cpp_and_rust_daemons_match_on_request_id_surface_scenario
cpp_and_rust_daemons_match_on_scm_saved_state_scenario
cpp_and_rust_daemons_match_on_short_alias_cli_scenario
cpp_and_rust_daemons_match_on_since_command_surface_scenario
cpp_and_rust_daemons_match_on_since_fresh_instance_scenario
cpp_and_rust_daemons_match_on_since_relative_root_scenario
cpp_and_rust_daemons_match_on_size_expression_scenario
cpp_and_rust_daemons_match_on_smoke_scenario
cpp_and_rust_daemons_match_on_subscription_defer_vcs_scenario
cpp_and_rust_daemons_match_on_subscription_delivery_scenario
cpp_and_rust_daemons_match_on_subscription_disconnect_cleanup_scenario
cpp_and_rust_daemons_match_on_subscription_drop_state_scenario
cpp_and_rust_daemons_match_on_subscription_recrawl_warning_scenario
cpp_and_rust_daemons_match_on_subscription_state_sync_scenario
cpp_and_rust_daemons_match_on_subscription_validation_scenario
cpp_and_rust_daemons_match_on_trigger_contract_surface_scenario
cpp_and_rust_daemons_match_on_trigger_definition_surface_scenario
cpp_and_rust_daemons_match_on_trigger_del_persistence_scenario
cpp_and_rust_daemons_match_on_trigger_execution_scenario
cpp_and_rust_daemons_match_on_trigger_overlap_scenario
cpp_and_rust_daemons_match_on_trigger_recrawl_scenario
cpp_and_rust_daemons_match_on_trigger_registration_validation_scenario
cpp_and_rust_daemons_match_on_trigger_restart_scenario
cpp_and_rust_daemons_match_on_trigger_since_env_scenario
cpp_and_rust_daemons_match_on_two_deep_find_metadata_scenario
cpp_and_rust_daemons_match_on_type_expression_scenario
cpp_and_rust_daemons_match_on_watch_admission_config_scenario
cpp_and_rust_daemons_match_on_watch_canonicalization_scenario
cpp_and_rust_daemons_match_on_watch_del_all_no_save_state_persistence_scenario
cpp_and_rust_daemons_match_on_watch_del_all_teardown_scenario
cpp_and_rust_daemons_match_on_watch_del_no_save_state_persistence_scenario
cpp_and_rust_daemons_match_on_watch_identity_scenario
cpp_and_rust_daemons_match_on_watch_project_root_files_scenario
cpp_and_rust_daemons_match_on_watched_root_removal_scenario
cpp_and_rust_daemons_match_on_watcher_runtime_scenario
```

Each scenario runs the same scripted filesystem/protocol scenario against both the
upstream C++ daemon (`WATCHMAN_CPP_BIN`) and the Rust daemon, then asserts that
normalized snapshots are equal (`assert_cpp_rust_scenario_matches`).

  </context>
</consult>
