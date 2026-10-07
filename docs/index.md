# watchman-rs docs

`watchman-rs` provides a Watchman-compatible daemon, a Rust client API, a
Unison filesystem-monitor helper, diagnostics, and a BSER codec.

| Task | Guide |
| --- | --- |
| Install, launch, or use the Unison helper | [Getting started](getting-started.md) |
| Configure discovery, roots, or helper backends | [Configuration](configuration.md) |
| Look up daemon flags and diagnostic commands | [CLI reference](cli.md) |
| Embed the Rust client or BSER codec | [API reference](api.md) |
| Understand crate boundaries and runtime flow | [Architecture](architecture.md) |
| Build locally or understand release packaging | [Development](development.md) |
| Run workspace, parity, or real-Unison checks | [Testing](testing.md) |
| Test a candidate end to end on each OS | [Linux](testing/linux.md), [macOS](testing/macos.md), [Windows](testing/windows.md) |
| Test Git, Jest, Django, Metro, or Mercurial integration | [Downstream sandbox guide](downstream-sandbox-plan.md) |
| Check the supported compatibility boundary and evidence | [Compatibility profile](compatibility.md) |
| Diagnose failures, stop the daemon, or remove an installation | [Troubleshooting](troubleshooting.md) |

Contributors should also read [Contributing](../CONTRIBUTING.md).
[TODO.md](../TODO.md) tracks remaining qualification and release work.
