/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Fixtures shared by the integration suites. Each suite compiles this module
//! separately and uses a subset.
#![allow(dead_code, unused_imports)]

use std::fmt::Write as _;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use watchman::config::reload_global_config;

pub use test_support::{
    EnvVarGuard, env_lock, marked_dir, poll_until, subdir, temp_root, tempdir, wait_for_absence,
    wait_for_path, wait_until, wait_until_for,
};
#[cfg(unix)]
pub use test_support::{
    FakeCli, connect_unix_stream, spawn_fake_daemon, wait_for_socket, write_envelope,
    write_executable,
};

#[cfg(unix)]
mod daemon;
#[cfg(unix)]
mod state_server;

#[cfg(unix)]
pub use daemon::*;
#[cfg(unix)]
pub use state_server::*;

/// Reads into `buf` until data arrives, retrying read timeouts until `deadline`.
#[cfg(unix)]
pub fn read_until_deadline(
    stream: &mut impl std::io::Read,
    buf: &mut [u8],
    deadline: Instant,
) -> std::io::Result<usize> {
    loop {
        match stream.read(buf) {
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) && Instant::now() < deadline => {}
            result => return result,
        }
    }
}

/// Reads one complete BSER frame, or `None` if the peer closed the connection
/// before sending any byte of it. Panics on a malformed or truncated frame, or
/// when `timeout` passes first.
#[cfg(unix)]
pub fn read_bser_frame(stream: &mut impl std::io::Read, timeout: Duration) -> Option<Vec<u8>> {
    let deadline = Instant::now() + timeout;
    let mut frame = Vec::new();
    let total_len = loop {
        let mut byte = [0];
        let read = read_until_deadline(stream, &mut byte, deadline)
            .unwrap_or_else(|error| panic!("frame read should succeed: {error}"));
        if read == 0 {
            assert!(frame.is_empty(), "daemon closed connection mid-frame");
            return None;
        }
        frame.push(byte[0]);
        let header =
            serde_bser::frame::FrameHeader::parse(&frame, serde_bser::frame::Limits::RESPONSE)
                .unwrap_or_else(|error| panic!("unexpected BSER frame: {error}"));
        if let Some(header) = header {
            break header.total_len;
        }
    };
    while frame.len() < total_len {
        let mut chunk = vec![0; total_len - frame.len()];
        let read = read_until_deadline(stream, &mut chunk, deadline)
            .unwrap_or_else(|error| panic!("frame read should succeed: {error}"));
        assert!(
            read > 0,
            "daemon closed connection before full frame arrived"
        );
        frame.extend_from_slice(&chunk[..read]);
    }
    Some(frame)
}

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

/// [`temp_root`] whose root carries a `.watchmanconfig`, so it is a watchable
/// project root.
pub fn marked_root() -> (tempfile::TempDir, PathBuf) {
    let (dir, root) = temp_root();
    marked_dir(&root);
    (dir, root)
}

/// Points the global configuration at a file (and `HOME` at a directory, or
/// unsets it) so no user configuration is layered in. Dropping restores the
/// environment and reloads the configuration from it. Hold [`env_lock`] for
/// the guard's lifetime.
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

/// Runs `f` with the global configuration loaded from `config` (and `HOME`
/// set to `home`, or unset), then restores the environment and configuration.
pub fn with_global_config<T>(
    config: Option<&Path>,
    home: Option<&Path>,
    f: impl FnOnce() -> T,
) -> T {
    let _state = env_lock();
    let _env = GlobalConfig::select(config, home);
    reload_global_config().expect("global config should load");
    f()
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

/// Recovers the path bytes a query rendered: valid UTF-8 is an ordinary
/// string, anything else is the protocol's explicit byte-string value.
pub fn rendered_path(value: &serde_json::Value) -> Option<Vec<u8>> {
    value
        .as_str()
        .map(|text| text.as_bytes().to_vec())
        .or_else(|| watchman::wire_value::as_byte_string(value))
}

/// Runs `command` to completion and returns its output, killing it and
/// failing the test if it outlives `timeout`.
pub fn output_within(command: &mut Command, timeout: Duration) -> std::process::Output {
    use process_control::{ChildExt, Control};

    command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("command should launch")
        .controlled_with_output()
        .time_limit(timeout)
        .terminate_for_timeout()
        .wait()
        .expect("command should be waitable")
        .unwrap_or_else(|| panic!("{command:?} still running after {timeout:?}"))
        .into_std_lossy()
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
