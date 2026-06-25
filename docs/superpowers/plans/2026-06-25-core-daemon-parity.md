# Core Daemon Parity Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Close approved Option A by making Unix socket startup match upstream defaults more closely, treating `--named-pipe-path` as a Unix compatibility no-op, reconciling stale docs/planning, and re-running the parity checks already used by this repo.

**Architecture:** Keep the diff small. Reuse the existing per-user runtime socket convention already present in `crates/watchman/src/daemon.rs` and `crates/watchman/src/main.rs`, then teach the daemon-side parser in `crates/watchman/src/args.rs` to default to that path instead of erroring when a daemon invocation omits `--unix-listener-path`. Lock the behavior with focused unit and lifecycle tests before touching docs/planning.

**Tech Stack:** Rust stable workspace, `structopt`, Unix domain sockets, Cargo test binaries, Markdown docs/planning under `docs/` and `.planning/`.

## Global Constraints

- Keep scope to approved Option A only: no Windows named-pipe transport, no helper-tool work, no watcher backend expansion beyond `inotify` / `fsevents`, and no non-local saved-state backend work.
- Preserve explicit socket precedence: when `--unix-listener-path` or `--sockname` is supplied, that path still wins over any default.
- Preserve existing compatibility behavior already covered by tests, especially `--sockname`, `--no-spawn`, `--no-local`, `--persistent`, and explicit-socket lifecycle tests in `crates/watchman/tests/daemon_lifecycle.rs`.
- Follow test-first changes: write the failing test, run it to prove the gap, make the minimal implementation change, then rerun the same test.
- Use repo-preferred verification commands via `mise exec -- cargo ...` when running workspace-wide checks; the underlying cargo command must remain the same as the documented check.
- Do not change product code outside the files listed below unless a failing test proves an adjacent file is required.

---

## File Structure Map

- `crates/watchman/src/args.rs`
  - Primary daemon/request argument parser.
  - Current gap: `TryFrom<DaemonArgs>` and `Args::parse()` still error with `missing --unix-listener-path/--sockname` for daemon invocations without an explicit socket.
- `crates/watchman/src/daemon.rs`
  - Current source of truth for runtime-path helpers: `default_socket_path()`, `discovery_file_path()`, and `runtime_dir()`.
  - Expected to remain the path-construction authority; only touch it if tests prove parser/runtime drift.
- `crates/watchman/src/main.rs`
  - Request-mode auto-spawn path already uses `request_socket_path()` with `watchman::daemon::default_socket_path()`.
  - Probably no code change, but keep it in review when validating explicit-socket precedence.
- `crates/watchman/tests/daemon_lifecycle.rs`
  - End-to-end binary startup and compatibility lifecycle coverage.
  - Add regression tests for default-socket startup and named-pipe no-op behavior.
- `crates/watchman/tests/rust_daemon_phase8.rs`
  - Connector/discovery parity tests around `WATCHMAN_SOCK` and CLI discovery.
  - Review only; change only if a new default-socket expectation belongs here.
- `docs/cli.md`
  - Already states the Unix `--named-pipe-path` compatibility no-op correctly; use as the target wording for the rest of the docs.
- `docs/configuration.md`
  - Currently says `--unix-listener-path` is required and `--named-pipe-path` is rejected.
- `docs/api.md`
  - Currently says `watchman` rejects `--named-pipe-path`.
- `docs/index.md`
  - Currently says `--named-pipe-path` is rejected explicitly.
- `docs/getting-started.md`
  - Currently demonstrates explicit socket startup only; update if Task 1 changes the recommended quick path.
- `docs/troubleshooting.md`
  - Currently treats missing `--unix-listener-path` and rejected `--named-pipe-path` as live failures.
- `README.md`
  - Currently says `--named-pipe-path` fails explicitly and tells users to add `--unix-listener-path` on startup failure.
- `.planning/PRD.md`
  - Still lists startup defaults and named-pipe behavior as open gaps.
- `.planning/TODO-TRACE.md`
  - Already says Unix `--named-pipe-path` is a compatibility no-op; update only if Task 1 changes the remaining startup-default wording.

### Task 1: Default daemon socket path parity in the parser

**Files:**
- Modify: `crates/watchman/src/args.rs:235-248`
- Modify: `crates/watchman/src/args.rs:373-376`
- Modify: `crates/watchman/src/args.rs:798-802`
- Test: `crates/watchman/src/args.rs:805-1388`

**Interfaces:**
- Consumes: `fn default_socket_path() -> PathBuf` in `crates/watchman/src/args.rs`; `pub fn default_socket_path() -> std::path::PathBuf` in `crates/watchman/src/daemon.rs` as the runtime-path reference.
- Produces: daemon invocations where `Args { unix_listener_path: PathBuf, .. }` is populated with the default per-user runtime socket path when the user starts daemon mode without `--unix-listener-path` / `--sockname`.

- [ ] **Step 1: Write the failing unit tests in `crates/watchman/src/args.rs`**

```rust
use std::ffi::OsString;
use std::sync::{Mutex, OnceLock};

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
    LOCK.get_or_init(|| Mutex::new(())).lock().unwrap()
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

        assert_eq!(
            args.unix_listener_path,
            runtime_dir.join(format!("watchman-{}.sock", unsafe { libc::geteuid() }))
        );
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

        assert_eq!(
            args.unix_listener_path,
            runtime_dir.join(format!("watchman-{}.sock", unsafe { libc::geteuid() }))
        );
    }

    let _ = std::fs::remove_dir_all(&runtime_dir);
}
```

- [ ] **Step 2: Run the focused args tests and confirm they fail on the current parser**

Run: `mise exec -- cargo test -p watchman args::tests::parse_foreground_defaults_socket_path_when_omitted -- --exact && mise exec -- cargo test -p watchman args::tests::cli_foreground_without_socket_becomes_daemon_with_default_socket -- --exact`

Expected: FAIL with the current `missing --unix-listener-path/--sockname` error path from `Args::parse()` / `TryFrom<DaemonArgs>`.

- [ ] **Step 3: Implement the minimal parser change in `crates/watchman/src/args.rs`**

```rust
// In TryFrom<DaemonArgs> for Args:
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

// In Args::parse():
let unix_listener_path = match (unix_listener_path, inetd) {
    (Some(unix_listener_path), _) => unix_listener_path,
    (None, _) => default_socket_path(),
};
```

Also keep `default_socket_path()` in `args.rs` byte-for-byte aligned with `crates/watchman/src/daemon.rs:178-187` unless you can reuse the daemon helper without introducing a cfg/module tangle.

- [ ] **Step 4: Run the focused args tests again**

Run: `mise exec -- cargo test -p watchman args::tests::parse_foreground_defaults_socket_path_when_omitted -- --exact && mise exec -- cargo test -p watchman args::tests::cli_foreground_without_socket_becomes_daemon_with_default_socket -- --exact`

Expected: PASS.

- [ ] **Step 5: Stop for review**

- Do not commit unless the user explicitly requests it.
- Summarize changed files and verification results.
- Stop for review.
- Stage files only if explicitly requested.

### Task 2: Unix named-pipe compatibility no-op and lifecycle coverage

**Files:**
- Modify: `crates/watchman/tests/daemon_lifecycle.rs:1419-1564`
- Modify: `crates/watchman/src/args.rs` only if the new lifecycle tests expose a remaining startup edge
- Review: `crates/watchman/src/main.rs:79-242`
- Review: `crates/watchman/src/daemon.rs:172-345`

**Interfaces:**
- Consumes: `Args { unix_listener_path, named_pipe_path, .. }`, `watchman::daemon::default_socket_path()`, `watchman::daemon::discovery_file_path()`, `spawn_requested_daemon()` and `request_socket_path()` behavior in `crates/watchman/src/main.rs`.
- Produces: end-to-end proof that on Unix, `--named-pipe-path` parses, does not disable Unix socket startup, and still allows the default runtime socket path when no explicit socket was supplied.

- [ ] **Step 1: Write the failing lifecycle tests in `crates/watchman/tests/daemon_lifecycle.rs`**

```rust
struct EnvVarGuard {
    key: &'static str,
    old: Option<std::ffi::OsString>,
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

#[cfg(unix)]
#[test]
fn binary_foreground_without_socket_uses_default_runtime_socket() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    signals::reset_stop_state_for_test();

    let runtime_dir = unique_path("foreground-default-runtime");
    std::fs::create_dir_all(&runtime_dir).unwrap();
    let socket = runtime_dir.join(format!("watchman-{}.sock", unsafe { libc::geteuid() }));
    let pidfile = runtime_dir.join("watchman-default.pid");

    {
        let _runtime_dir_guard = EnvVarGuard::set("XDG_RUNTIME_DIR", &runtime_dir);

        let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
            .args(["--foreground", "--pidfile", pidfile.to_str().unwrap()])
            .env("WATCHMAN_RUST_EXIT_AFTER_BIND", "1")
            .status()
            .expect("watchman binary should launch with default runtime socket");
        assert!(status.success());
        assert!(socket.exists());
        assert!(pidfile.exists());
    }

    let _ = std::fs::remove_dir_all(&runtime_dir);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn binary_named_pipe_only_on_unix_uses_default_runtime_socket() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    signals::reset_stop_state_for_test();

    let runtime_dir = unique_path("named-pipe-default-runtime");
    std::fs::create_dir_all(&runtime_dir).unwrap();
    let socket = runtime_dir.join(format!("watchman-{}.sock", unsafe { libc::geteuid() }));

    {
        let _runtime_dir_guard = EnvVarGuard::set("XDG_RUNTIME_DIR", &runtime_dir);

        let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
            .args([
                "--foreground",
                "--named-pipe-path",
                "\\\\.\\pipe\\watchman-test",
            ])
            .env("WATCHMAN_RUST_EXIT_AFTER_BIND", "1")
            .status()
            .expect("watchman binary should ignore named-pipe-path on unix");
        assert!(status.success());
        assert!(socket.exists());
    }

    let _ = std::fs::remove_dir_all(&runtime_dir);
    signals::reset_stop_state_for_test();
}
```

- [ ] **Step 2: Run just the new lifecycle tests and prove the current binary still fails**

Run: `mise exec -- cargo test -p watchman --test daemon_lifecycle binary_foreground_without_socket_uses_default_runtime_socket -- --exact --nocapture && mise exec -- cargo test -p watchman --test daemon_lifecycle binary_named_pipe_only_on_unix_uses_default_runtime_socket -- --exact --nocapture`

Expected: FAIL before the parser change from Task 1 lands everywhere the binary uses it; after Task 1, the first run may expose any remaining lifecycle cleanup/assertion issue instead.

- [ ] **Step 3: Make the minimal runtime-compatible fix, only if the lifecycle tests still fail after Task 1**

```rust
// No code change should be needed beyond Task 1.
// If a lifecycle test still fails, keep the runtime side on these exact shapes:
fn request_socket_path(request: &RequestCommand) -> std::path::PathBuf {
    request
        .sockname
        .clone()
        .unwrap_or_else(watchman::daemon::default_socket_path)
}

pub fn default_socket_path() -> std::path::PathBuf {
    runtime_dir().join(format!("watchman-{}.sock", unsafe { libc::geteuid() }))
}
```

Do **not** add Windows named-pipe transport. The only accepted behavior for this task is: Unix accepts the flag, stores/parses it, and still binds a Unix socket.

- [ ] **Step 4: Re-run the focused lifecycle checks plus the existing explicit-socket compatibility tests**

Run: `mise exec -- cargo test -p watchman --test daemon_lifecycle binary_foreground_without_socket_uses_default_runtime_socket -- --exact --nocapture && mise exec -- cargo test -p watchman --test daemon_lifecycle binary_named_pipe_only_on_unix_uses_default_runtime_socket -- --exact --nocapture && mise exec -- cargo test -p watchman --test daemon_lifecycle binary_accepts_named_pipe_path_for_compatibility_on_unix_startup -- --exact --nocapture && mise exec -- cargo test -p watchman --test daemon_lifecycle binary_accepts_upstream_short_daemon_aliases_for_startup -- --exact --nocapture`

Expected: PASS. The new default-path tests pass, and the pre-existing explicit-socket compatibility tests still pass unchanged.

- [ ] **Step 5: Stop for review**

- Do not commit unless the user explicitly requests it.
- Summarize changed files and verification results.
- Stop for review.
- Stage files only if explicitly requested.

### Task 3: Reconcile docs and planning with the implemented behavior

**Files:**
- Modify: `docs/configuration.md`
- Modify: `docs/api.md`
- Modify: `docs/index.md`
- Modify: `docs/getting-started.md`
- Modify: `docs/troubleshooting.md`
- Modify: `docs/cli.md` only if wording drift is needed to keep it the source of truth
- Modify: `README.md`
- Modify: `.planning/PRD.md`
- Modify: `.planning/TODO-TRACE.md`

**Interfaces:**
- Consumes: implemented behavior from Tasks 1-2; current correct CLI wording already in `docs/cli.md:86-93`; default-socket helpers in `crates/watchman/src/daemon.rs:172-187`; connector discovery in `crates/watchman/src/client.rs:162-255`.
- Produces: docs and planning that consistently say (a) default daemon startup uses the per-user runtime socket path, (b) explicit `--unix-listener-path` / `--sockname` still wins, and (c) Unix `--named-pipe-path` is accepted but ignored.

- [ ] **Step 1: Write the doc edits as a single consistency sweep**

Use this wording pattern everywhere the stale contradiction appears:

```md
- `--unix-listener-path=PATH` is optional on Unix. If omitted for daemon startup,
  `watchman` binds the default per-user runtime socket path used by
  `crates/watchman/src/daemon.rs`.
- `--named-pipe-path=PATH` is accepted on Unix for CLI compatibility and is
  ignored by the current Unix-domain transport implementation.
```

Required doc/planning outcomes:

- `docs/configuration.md`: replace the “required/rejected” table rows and the old failure text.
- `docs/api.md`: replace the note that says `watchman` rejects `--named-pipe-path`.
- `docs/index.md`: replace the limitation bullet that says the flag is rejected.
- `docs/getting-started.md`: update the first-run path so the examples can mention explicit sockets as overrides, not mandatory startup syntax.
- `docs/troubleshooting.md`: remove the stale “missing --unix-listener-path” and rejected named-pipe guidance; replace with runtime-dir / bind-failure guidance grounded in `daemon.rs`.
- `README.md`: align quick-start and troubleshooting bullets with the new default-path behavior and Unix no-op flag semantics.
- `.planning/PRD.md`: move startup defaults and Unix named-pipe handling out of “remaining gaps”; keep Windows named-pipe transport as deferred.
- `.planning/TODO-TRACE.md`: update only the parts that still describe startup defaults as an open gap.

- [ ] **Step 2: Verify the updated docs with focused reads before moving on**

Run:

```bash
git diff -- docs README.md .planning/PRD.md .planning/TODO-TRACE.md
```

Expected: every changed sentence about sockets/named pipes matches the current code and tests; no doc still says Unix `--named-pipe-path` is rejected.

- [ ] **Step 3: Stop for review**

- Do not commit unless the user explicitly requests it.
- Summarize changed files and verification results.
- Stop for review.
- Stage files only if explicitly requested.

### Task 4: Final review and parity verification

**Files:**
- Review only: `crates/watchman/src/args.rs`
- Review only: `crates/watchman/tests/daemon_lifecycle.rs`
- Review only: `docs/configuration.md`
- Review only: `README.md`
- Review only: `.planning/PRD.md`

**Interfaces:**
- Consumes: all prior tasks.
- Produces: one reviewable branch state with passing workspace checks and the current parity smoke test.

- [ ] **Step 1: Re-run the exact repo-wide verification commands**

Run:

```bash
mise exec -- cargo build --workspace
mise exec -- cargo test --workspace
WATCHMAN_CPP_BIN="${WATCHMAN_CPP_BIN:-$(command -v watchman)}" mise exec -- cargo test -p watchman --test cpp_smoketest -- --ignored --test-threads=1
```

Expected:

- `cargo build --workspace`: PASS
- `cargo test --workspace`: PASS
- ignored parity smoke test: PASS when an upstream C++ `watchman` binary is installed

If someone asks for `cargo test -p watchman --test upstream_smoke -- --ignored`, note that this repo currently uses `crates/watchman/tests/cpp_smoketest.rs` instead; there is no `upstream_smoke` target in the tree.

- [ ] **Step 2: Inspect the final diff for accidental scope creep**

Run:

```bash
git status --short
git diff -- crates/watchman/src/args.rs crates/watchman/src/main.rs crates/watchman/src/daemon.rs crates/watchman/tests/daemon_lifecycle.rs docs README.md .planning/PRD.md .planning/TODO-TRACE.md
```

Expected: only the approved Option A files changed; no helper-tool, Windows transport, watcher-backend, or saved-state-scope changes appear.

- [ ] **Step 3: Stop for review**

- Do not commit unless the user explicitly requests it.
- Summarize changed files and verification results.
- Stop for review.
- Stage files only if explicitly requested.

## Execution Handoff

Plan complete and saved to `docs/superpowers/plans/2026-06-25-core-daemon-parity.md`.

Two execution options:

1. **Subagent-Driven (recommended)** - dispatch a fresh subagent per task, review between tasks, fast iteration
2. **Inline Execution** - execute tasks in one session using `superpowers:executing-plans`, with checkpoints for review
