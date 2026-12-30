# Test end to end on Windows

Use this guide to test the workspace on native Windows x86_64. Windows has
named-pipe transport and native helper tests, but no published release archive.
Watchman-helper and real-Unison acceptance are not qualified on Windows. See
the [platform support matrix](../development.md#platform-support) before making
release claims.

## Prepare a native test host

Use a disposable Windows VM with a local NTFS checkout, Git, PowerShell, and
stable Rust for `x86_64-pc-windows-msvc`. Install the Visual Studio C++ build
tools and Windows SDK required by that Rust target, plus `rustfmt` and `clippy`.
Run from the repository root in a fresh PowerShell session.

WSL and Linux containers do not exercise Windows named pipes or native Windows
notifications. Do not use them as Windows E2E evidence. Tests own temporary
fixtures and child processes; do not attach to or stop a user's existing daemon.

The examples use Cargo directly. If using mise, prefix each Cargo or Rust
command with `mise exec --` and record the selected toolchain.

```powershell
$ErrorActionPreference = 'Stop'
$qualificationDir = Join-Path $env:TEMP ("wm-e2e-windows-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $qualificationDir | Out-Null
git rev-parse HEAD | Set-Content (Join-Path $qualificationDir 'revision.txt')
git status --short | Set-Content (Join-Path $qualificationDir 'worktree.txt')
git diff --binary --output="$qualificationDir/worktree.patch"
[System.Runtime.InteropServices.RuntimeInformation]::OSDescription |
    Set-Content (Join-Path $qualificationDir 'host.txt')
[System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture |
    Add-Content (Join-Path $qualificationDir 'host.txt')
rustc -Vv | Set-Content (Join-Path $qualificationDir 'toolchain.txt')
cargo -V | Add-Content (Join-Path $qualificationDir 'toolchain.txt')
Start-Transcript -Path (Join-Path $qualificationDir 'commands.log')
```

Require an x86_64 Windows host/toolchain for this lane. Use a clean, committed
candidate for final evidence. Preserve untracked inputs separately if testing
development changes; a Git diff does not capture them.

PowerShell's `$ErrorActionPreference` does not reliably stop on native command
failures. The examples below explicitly check `$LASTEXITCODE`; do not remove
those checks or infer success only from the last command in a block.

## 1. Build and test the workspace

```powershell
cargo metadata --locked --format-version 1 | Out-Null
if ($LASTEXITCODE -ne 0) { throw 'Locked metadata failed' }
cargo build --locked --workspace
if ($LASTEXITCODE -ne 0) { throw 'Workspace build failed' }
cargo fmt --check
if ($LASTEXITCODE -ne 0) { throw 'Formatting failed' }
cargo clippy --locked --workspace --all-targets -- -D warnings
if ($LASTEXITCODE -ne 0) { throw 'Clippy failed' }
cargo test --locked --workspace --doc
if ($LASTEXITCODE -ne 0) { throw 'Doctests failed' }
cargo test --locked --workspace --tests -- --test-threads=1
if ($LASTEXITCODE -ne 0) { throw 'Workspace tests failed' }
```

Build before process tests and serialize them. The
[Windows CI job](../../.github/workflows/rust.yml) (temporarily disabled) runs a locked build
and workspace tests. The formatting, Clippy, and explicit doctest checks above
are additional local checks, not a claim that Windows CI runs them separately.

## 2. Test the real named-pipe daemon and client

Run the Windows-only process target with its output visible:

```powershell
cargo test --locked -p watchman --test windows_named_pipe -- --test-threads=1 --nocapture
if ($LASTEXITCODE -ne 0) { throw 'Named-pipe E2E failed' }
```

Require `foreground_named_pipe_handles_framing_concurrent_clients_and_shutdown`
to execute and pass. It starts the built daemon on a unique named pipe and
checks:

- Rust client connection and a protocol version response.
- JSON framing, malformed-request rejection, and endpoint reporting.
- Concurrent clients reaching the same daemon PID.
- A real CLI request using BSER v2.
- `shutdown-server`, process exit, and pipe closure.

The fixture cleans up its own child process. This is transport/process evidence;
it does not establish Windows Watchman-helper subscriptions or real-Unison
synchronization.

## 3. Test the native helper process

```powershell
cargo test --locked -p unison-fsmonitor --test notify_e2e -- --test-threads=1 --nocapture
if ($LASTEXITCODE -ne 0) { throw 'Native helper E2E failed' }
cargo test --locked -p unison-fsmonitor --test protocol_process -- --test-threads=1 --nocapture
if ($LASTEXITCODE -ne 0) { throw 'Helper protocol process tests failed' }
cargo test --locked -p watchman-client --test framing -- --test-threads=1 --nocapture
if ($LASTEXITCODE -ne 0) { throw 'Client framing tests failed' }
```

Require `native_backend_reports_a_created_file_to_a_waiter` to execute and pass.
It forces `notify`, starts the helper, creates a file, and requires a change
notification through the V1 helper protocol. Other tests check fallback and
protocol-input behavior, but some cases within these targets are Unix-only.
Record the executed test names/counts, not just the target's exit status.

## 4. Record the acceptance gaps before a Windows release

Do not run the Unix commands from the [Linux guide](LINUX.md) and count an empty
test target as acceptance. Both `watchman_e2e.rs` and `unison_e2e.rs` begin with
`#![cfg(unix)]`; on Windows they do not execute their E2E tests, even with
`--ignored`.

The following work remains necessary before adding Windows release artifacts:

1. Add Windows-capable helper fixtures with unique named pipes, isolated roots,
   explicit daemon selection, bounded waits, and child-process cleanup. Verify
   forced Watchman subscriptions, delivery after edits, reset, daemon restart,
   and recovery when a nested watch path has disappeared.
2. Provide a compatible native Windows Unison executable and helper discovery.
   Run real `unison -repeat watch` separately with `notify` and `watchman` forced.
   Require helper/backend evidence and synchronization after an edit without
   restarting Unison. Record the Unison version and executable hash.
3. Define a Windows upstream oracle and consumer/application parity lane.
   The current pinned-oracle profile and parity scripts qualify Linux/macOS;
   neither a substitute oracle nor the Linux Boat matrix establishes Windows
   compatibility.
4. Add Windows packaging and a host-native installation verifier. The current
   release configuration publishes only Linux/macOS archives. Do not use
   `verify-release-archives.sh` on Windows as runtime qualification: its native
   execution path supports Linux and macOS only.

These are missing gates, not steps implemented by this guide. Until they exist
and pass, report Windows results as workspace, transport, and native-helper
testing only. Keep Windows outside the published-archive support boundary.

## Save the result

```powershell
Stop-Transcript
```

Copy the evidence directory to durable storage. Include command exit statuses,
the revision and any development inputs, host/filesystem details, toolchain,
executed test names, and failures. Mark Unix-only and unimplemented acceptance
checks as unrun. A zero-test result, WSL pass, or configured CI job is not a
Windows E2E qualification pass.
