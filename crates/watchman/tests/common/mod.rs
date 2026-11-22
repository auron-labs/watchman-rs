/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Fixtures shared by the integration suites. Each suite compiles this module
//! separately and uses a subset.
#![allow(dead_code, unused_imports)]

use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use watchman::config::reload_global_config;
use watchman::signals;

#[cfg(unix)]
mod daemon;
#[cfg(unix)]
mod fake_watchman;
#[cfg(unix)]
mod state_server;

#[cfg(unix)]
pub use daemon::*;
#[cfg(unix)]
pub use fake_watchman::*;
#[cfg(unix)]
pub use state_server::*;

/// Watcher backend the daemon selects by default on this platform. Spelled out
/// rather than read from `watcher::default_watcher` so a wrong default fails.
pub const PLATFORM_WATCHER: &str = if cfg!(target_os = "macos") {
    "fsevents"
} else {
    "inotify"
};

/// The capability the daemon advertises for [`PLATFORM_WATCHER`].
pub const PLATFORM_WATCHER_CAPABILITY: &str = if cfg!(target_os = "macos") {
    "watcher-fsevents"
} else {
    "watcher-inotify"
};

/// A positive clock sync timeout must leave the platform watcher enough time
/// to observe the cookie. FSEvents is not guaranteed to report within the
/// minimum sync interval, so tests that need a genuine sync use this budget.
pub const CLOCK_SYNC_TIMEOUT_MS: u64 = 2_000;

/// Whether the filesystem can hold path components that are not valid UTF-8.
/// APFS rejects them with `EILSEQ` before any product code runs.
pub const NON_UTF8_NAMES: bool = cfg!(not(target_os = "macos"));

pub fn env_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

pub fn env_lock_guard() -> MutexGuard<'static, ()> {
    env_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub struct EnvVarGuard {
    key: &'static str,
    old: Option<OsString>,
}

impl EnvVarGuard {
    pub fn set<V: AsRef<OsStr>>(key: &'static str, value: V) -> Self {
        let old = std::env::var_os(key);
        unsafe { std::env::set_var(key, value) };
        Self { key, old }
    }

    pub fn unset(key: &'static str) -> Self {
        let old = std::env::var_os(key);
        unsafe { std::env::remove_var(key) };
        Self { key, old }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        match self.old.as_ref() {
            Some(value) => unsafe { std::env::set_var(self.key, value) },
            None => unsafe { std::env::remove_var(self.key) },
        }
    }
}

/// Serializes tests that touch process-global state (environment, signals,
/// global config, logging) and resets the signal stop/reload flags around the
/// test. Declare it first so it is dropped last.
pub struct ProcessState {
    _lock: MutexGuard<'static, ()>,
}

pub fn process_state() -> ProcessState {
    let lock = env_lock_guard();
    signals::reset_stop_state_for_test();
    signals::reset_reload_state_for_test();
    ProcessState { _lock: lock }
}

impl Drop for ProcessState {
    fn drop(&mut self) {
        signals::reset_stop_state_for_test();
        signals::reset_reload_state_for_test();
    }
}

/// Points the global configuration at a file (and `HOME` at a directory, or
/// unsets it) so no user configuration is layered in. Dropping restores the
/// environment and reloads the configuration from it. Hold a
/// [`ProcessState`] for the guard's lifetime.
pub struct GlobalConfig {
    // Field order is drop order: restore the variables before the reload.
    _config: EnvVarGuard,
    _home: EnvVarGuard,
    _reload: ReloadGlobalConfigOnDrop,
}

struct ReloadGlobalConfigOnDrop;

impl Drop for ReloadGlobalConfigOnDrop {
    fn drop(&mut self) {
        let _ = reload_global_config();
    }
}

impl GlobalConfig {
    /// Sets the environment without loading, for tests that load (or expect
    /// loading to fail) once their fixture files exist.
    pub fn select(config: Option<&Path>, home: Option<&Path>) -> Self {
        let config = match config {
            Some(path) => EnvVarGuard::set("WATCHMAN_CONFIG_FILE", path),
            None => EnvVarGuard::unset("WATCHMAN_CONFIG_FILE"),
        };
        let home = match home {
            Some(path) => EnvVarGuard::set("HOME", path),
            None => EnvVarGuard::unset("HOME"),
        };
        Self {
            _config: config,
            _home: home,
            _reload: ReloadGlobalConfigOnDrop,
        }
    }

    /// Selects `config` with `HOME` unset and loads it.
    pub fn load(config: &Path) -> Self {
        let guard = Self::select(Some(config), None);
        reload_global_config().expect("global config should load");
        guard
    }
}

/// A fresh scratch directory removed on drop. The short prefix keeps socket
/// paths under the Unix `SUN_LEN` limit even when `TMPDIR` is long.
pub fn temp_dir() -> TempDir {
    TempDir::with_prefix("wm-").expect("create test directory")
}

/// A fresh scratch directory together with its canonical path. The daemon
/// registers roots by canonical path, so fixtures must compare against it on
/// platforms where the temp dir is reached through a symlink.
pub fn temp_root() -> (TempDir, PathBuf) {
    let dir = temp_dir();
    let path = std::fs::canonicalize(dir.path()).expect("temp dir should canonicalize");
    (dir, path)
}

/// Creates and returns the canonical path of `name` inside `dir`.
pub fn subdir(dir: &TempDir, name: &str) -> PathBuf {
    let path = dir.path().join(name);
    std::fs::create_dir_all(&path).expect("create test subdirectory");
    std::fs::canonicalize(&path).expect("canonicalize test subdirectory")
}

#[cfg(windows)]
pub fn named_pipe_path(name: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    PathBuf::from(format!(
        r"\\.\pipe\watchman-rs-test-{name}-{}-{id}",
        std::process::id()
    ))
}

/// Polls `condition` every 10ms until it holds, panicking after `timeout`.
pub fn wait_until_for(what: &str, timeout: Duration, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out after {timeout:?} waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub fn wait_until(what: &str, condition: impl FnMut() -> bool) {
    wait_until_for(what, Duration::from_secs(10), condition);
}

/// [`wait_until`] for conditions that need to await (client round trips).
pub async fn wait_until_async<Fut: Future<Output = bool>>(
    what: &str,
    mut condition: impl FnMut() -> Fut,
) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition().await {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

pub fn wait_for_path(path: &Path) {
    wait_until(&format!("{} to exist", path.display()), || path.exists());
}

pub fn wait_for_absence(path: &Path) {
    wait_until(&format!("{} to be removed", path.display()), || {
        !path.exists()
    });
}

/// Recovers the path bytes a query rendered: valid UTF-8 is an ordinary
/// string, anything else is the protocol's explicit byte-string value.
pub fn rendered_path(value: &serde_json::Value) -> Option<Vec<u8>> {
    value
        .as_str()
        .map(|text| text.as_bytes().to_vec())
        .or_else(|| watchman::protocol_value::as_byte_string(value))
}

pub fn watchman_command() -> Command {
    Command::new(env!("CARGO_BIN_EXE_watchman"))
}

/// Sends daemon discovery and default socket paths into `dir` so tests never
/// read or replace the real user's discovery file.
pub fn isolated_runtime_env(dir: &Path) -> [EnvVarGuard; 2] {
    [
        EnvVarGuard::set("XDG_RUNTIME_DIR", dir),
        EnvVarGuard::unset("WATCHMAN_SOCK"),
    ]
}

#[cfg(unix)]
pub fn write_executable(path: &Path, contents: impl AsRef<[u8]>) {
    use std::os::unix::fs::PermissionsExt;

    std::fs::write(path, contents).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Writes a trigger command into `root` that records its cwd, `WATCHMAN_*`
/// environment, arguments and stdin into `output`.
#[cfg(unix)]
pub fn write_trigger_script(root: &Path, output: &Path) -> PathBuf {
    let script = root.join("record-trigger.sh");
    let out = output.display();
    let mut contents = format!("#!/bin/sh\nprintf 'cwd=%s\\n' \"$PWD\" >> \"{out}\"\n");
    for var in [
        "WATCHMAN_ROOT",
        "WATCHMAN_SOCK",
        "WATCHMAN_TRIGGER",
        "WATCHMAN_RELATIVE_ROOT",
        "WATCHMAN_FILES_OVERFLOW",
        "WATCHMAN_CLOCK",
        "WATCHMAN_SINCE",
    ] {
        writeln!(contents, "printf '{var}=%s\\n' \"${{{var}}}\" >> \"{out}\"").unwrap();
    }
    writeln!(
        contents,
        "printf 'WATCHMAN_SINCE_IS_SET=%s\\n' \"${{WATCHMAN_SINCE+true}}\" >> \"{out}\"\nprintf 'args=%s\\n' \"$*\" >> \"{out}\"\ncat >> \"{out}\""
    )
    .unwrap();
    write_executable(&script, contents);
    script
}

/// Runs `git` in `cwd`, isolated from the user's and system git configuration.
pub fn git_command(cwd: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(cwd)
        .env("HOME", cwd)
        .env("XDG_CONFIG_HOME", cwd.join(".config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_PAGER", "cat");
    command
}

pub fn git(cwd: &Path, args: &[&str]) {
    git_output(cwd, args);
}

pub fn git_output(cwd: &Path, args: &[&str]) -> String {
    let output = git_command(cwd)
        .args(args)
        .output()
        .expect("git must be installed to run SCM tests");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// Initializes a repository on `main` with one commit containing `base.txt`.
pub fn init_git_repo(root: &Path) {
    git(root, &["init", "-b", "main"]);
    git(root, &["config", "user.email", "watchman@example.com"]);
    git(root, &["config", "user.name", "Watchman Test"]);
    std::fs::write(root.join("base.txt"), b"base\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "base"]);
}
