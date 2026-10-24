## Assistant

Completed and pushed the Linux E2E campaign. The durable report is
[linux-e2e-2026-10-16.md](/home/user/watchman-rs/.scratch/linux-e2e-2026-10-16.md).

Tested revision: `cea41a0` Branch head: `93cddec` (documentation-only evidence
update) Worktree: clean and pushed.

Results:

- Complete Rust source gate, audit, release guardrails: passed.
- Real Unison with forced `notify` and `watchman`: passed.
- Bounded codec/framing fuzz tests: passed.
- Boat downstream matrix: 32/32 passed; eight comparisons covering 63 scenarios.
- Linux-only packaged archive verifier: passed.
- Pinned Watchman parity: 64 passed, 29 failed, 17 filtered.
- Eleven fix/test commits pushed, covering trigger overlap, `defer_vcs`, root
  replacement, state notifications, case-only renames, and empty query
  generators.

Qualification remains blocked because:

- 29 parity scenarios remain unresolved, including real query, SCM, permission,
  recrawl, subscription, and watcher gaps plus unsupported Watchman 4.9 oracle
  surfaces.
- The configured macOS archives require Apple SDK frameworks unavailable on
  Linux.
- Boat VM creation returns HTTP 403; the matrix used an existing account-owned
  Boat VM.
- Sections 6–10 require unimplemented randomized/fault/scale/24-hour-soak and
  expanded packaged-acceptance harnesses.

Skipped/unverified: complete three-platform archives and the section 6–10
extended campaigns. Risk: this is not sufficient evidence for the documented
beta-release decision.

## User

what can we do so you can complete the full verification?

## Assistant

To complete the verification exactly as `docs/testing/LINUX.md` defines it, we
need three infrastructure inputs and one compatibility decision.

1. Decide the parity oracle

The pinned Watchman 4.9 oracle does not implement several surfaces that the
compatibility profile currently requires. Choose one:

- Recommended: pin a newer upstream Watchman build and update the compatibility
  profile to match it.
- Alternatively: keep 4.9 and remove unsupported scenarios from the required
  profile.
- Hardest: maintain multiple oracle versions with version-specific expectations.

Without this decision, some of the 29 parity failures cannot become green
regardless of Rust changes.

2. Provide release-build infrastructure

We need a macOS host or CI runner with:

- Xcode and the macOS SDK
- Rust targets for `x86_64-apple-darwin` and `aarch64-apple-darwin`
- GoReleaser, Zig, and `cargo-zigbuild`
- Access to this branch

That host must build the exact configured archive set and return `dist/`
unchanged for Linux package verification. Cross-compiling on Linux cannot
legally or technically supply the missing Apple frameworks.

3. Fix Boat access

Either:

- Grant the current Boat API key `sandbox.create`, or
- Add/approve runner support for `--sandbox <existing-id>` so an existing VM is
  accepted as official evidence.

The existing-VM workaround passed all 32 cases, but it does not follow the
documented disposable-VM workflow exactly.

4. Build and run the missing campaigns

Sections 6–10 describe substantial work that is not implemented yet:

- Seeded differential filesystem campaign
- Live fault injection, including kernel overflow and disk/state failures
- Extended three-lane Unison outage/recovery workloads
- Scale tests with 1K/10K/100K files and 1/10/50 clients
- Minimum 24-hour daemon and Unison soak runs
- Longer fuzzing and packaged-helper recovery/upgrade/rollback tests

For these we need:

- Two disposable Ubuntu VMs with root access
- Durable artifact storage
- At least 24 uninterrupted hours—realistically 2–4 days for all lanes
- Agreed latency, memory, and resource-growth budgets before running section 9

Once those are available, I can implement the missing harnesses, fix
reproducible Rust failures, run the campaigns, and update the evidence report.

The immediate decisions needed from you are: which Watchman oracle policy to
use, access to a macOS/Xcode runner, and either Boat create permission or
approval to formalize existing-sandbox execution.
