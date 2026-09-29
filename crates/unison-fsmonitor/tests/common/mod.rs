//! Shared process-level fixtures for the unison-fsmonitor test suites.
//!
//! Every fixture owns a unique endpoint and root beneath the workspace
//! `target/` directory (or the canonicalized temp directory for native-only
//! tests), a `.watchmanconfig` marker, bounded read timeouts, and drop-time
//! cleanup so daemon and helper processes never attach to a user's real
//! Watchman state. Tests that mutate process environment (`WATCHMAN_SOCK`,
//! `UNISON_FSMONITOR_BACKEND`, `PATH`) run serialized via `--test-threads=1`.
#![allow(dead_code)]

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::io::{AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::timeout;

/// One bounded read deadline for every protocol exchange. A stuck helper or
/// daemon fails the test instead of hanging the suite. Generous because a
/// real daemon's first `START` acknowledgement includes watch-project and
/// subscription settle, which can take tens of seconds on a loaded host.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(60);

pub type StdoutLines = Lines<BufReader<ChildStdout>>;

/// Compact unique suffix: process id plus a per-process counter. A full
/// nanosecond timestamp would add 39 digits to every fixture name, and
/// fixture directories sit beneath the (already deep) workspace `target/`
/// tree — the daemon's Unix socket must stay within the ~108-byte
/// `sockaddr_un` budget on CI checkouts.
fn unique_suffix() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    format!(
        "{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

/// `sockaddr_un.sun_path` is 108 bytes on Linux (104 on macOS), including
/// the trailing NUL. Fixture construction — not daemon startup — is where a
/// too-long socket path should fail.
const SOCKET_PATH_BUDGET: usize = 100;

/// Unique workspace-owned fixture directory. The daemon rejects socket
/// directories owned by another user, so isolated runtime trees live beneath
/// the workspace rather than a sandbox-provided /tmp whose ownership may be
/// remapped. Keep the name short: the runtime directory and socket suffix add
/// bytes before the platform Unix-socket path limit applies.
pub fn workspace_base(case: &str) -> PathBuf {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("canonicalize workspace root");
    workspace.join("target").join(format!(
        "ufm-{}-{}",
        &case[..case.len().min(12)],
        unique_suffix()
    ))
}

/// Unique root beneath the system temp directory, canonicalized so backend
/// events and routes share one path namespace even when TMPDIR is a symlinked
/// spelling (e.g. macOS /var -> /private/var).
pub fn temporary_root(case: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "unison-fsmonitor-{}-{}",
        &case[..case.len().min(12)],
        unique_suffix()
    ));
    std::fs::create_dir_all(&root).expect("create temporary root");
    root.canonicalize().expect("canonicalize temporary root")
}

/// Create a directory carrying the `.watchmanconfig` root marker and return
/// its canonical path.
pub fn marked_dir(path: &Path) -> PathBuf {
    std::fs::create_dir_all(path).expect("create marked directory");
    std::fs::write(path.join(".watchmanconfig"), "{}\n").expect("write root marker");
    path.canonicalize().expect("canonicalize marked directory")
}

/// A helper process command with the protocol pipes wired up. Callers add the
/// backend/endpoint environment they need, then spawn.
pub fn helper_command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_unison-fsmonitor"));
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// The workspace daemon binary, building it on first use so process tests can
/// run from a bare `cargo test` invocation.
pub fn watchman_binary() -> PathBuf {
    let test_exe = std::env::current_exe().expect("current test executable");
    let binary = test_exe
        .parent()
        .and_then(Path::parent)
        .expect("target debug directory")
        .join("watchman");
    if binary.is_file() {
        return binary;
    }
    let status = std::process::Command::new(env!("CARGO"))
        .args(["build", "-p", "watchman"])
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .status()
        .expect("build daemon for integration test");
    assert!(status.success(), "build daemon for integration test");
    binary
}

/// Start an isolated foreground daemon on the fixture's unique endpoint and
/// wait until the socket accepts connections. Unix-only: the daemon listener
/// is a Unix socket and `tokio::net::UnixStream` does not exist on Windows,
/// where these tests never run.
#[cfg(unix)]
pub async fn start_daemon(socket: &Path, log: &Path, pid: &Path) -> Child {
    let mut child = Command::new(watchman_binary())
        .args([
            "--foreground",
            "--no-save-state",
            "--unix-listener-path",
            socket.to_str().expect("UTF-8 socket path"),
            "--logfile",
            log.to_str().expect("UTF-8 log path"),
            "--pidfile",
            pid.to_str().expect("UTF-8 pid path"),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("start daemon");
    for _ in 0..100 {
        if tokio::net::UnixStream::connect(socket).await.is_ok() {
            return child;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    stop(&mut child).await;
    panic!("daemon did not accept connections; log: {}", read(log));
}

pub async fn stop(child: &mut Child) {
    let _ignored = child.kill().await;
    let _ignored = child.wait().await;
}

pub fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

/// Put a fixture's `bin/` first on PATH for a child process.
pub fn prepend_path(directory: &Path) -> OsString {
    let mut paths = vec![directory.to_path_buf()];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    std::env::join_paths(paths).expect("valid PATH entries")
}

pub async fn next_line(stdout: &mut StdoutLines, operation: &str) -> String {
    timeout(RESPONSE_TIMEOUT, stdout.next_line())
        .await
        .unwrap_or_else(|_| panic!("helper response timeout while waiting for {operation}"))
        .expect("read helper stdout")
        .expect("helper stdout closed")
}

/// A `RECURSIVE` report is valid for a change when it names the expected
/// path, one of its ancestors, or the whole replica (empty path).
pub fn reports_path_or_ancestor(line: &str, expected: &str) -> bool {
    line.strip_prefix("RECURSIVE ").is_some_and(|value| {
        let value = Path::new(value);
        value.as_os_str().is_empty() || Path::new(expected).starts_with(value)
    })
}

/// Drain one `CHANGES` batch up to `DONE`, returning the reported paths.
pub async fn drain_events(stdout: &mut StdoutLines, operation: &str) -> Vec<String> {
    let mut drained = Vec::new();
    loop {
        let line = next_line(stdout, operation).await;
        if line == "DONE" {
            return drained;
        }
        drained.push(line);
    }
}

pub async fn drain(stdout: &mut StdoutLines, operation: &str) {
    let _drained = drain_events(stdout, operation).await;
}

/// Issue `WAIT`/`CHANGES` until the expected path, one of its ancestors, or a
/// conservative root rescan is drained. Backends may deliver one change across
/// several batches, so a lone drain does not synchronize with the backend.
pub async fn wait_and_drain(
    stdin: &mut ChildStdin,
    stdout: &mut StdoutLines,
    replica: &str,
    expected: &str,
    operation: &str,
) {
    loop {
        stdin
            .write_all(format!("WAIT {replica}\n").as_bytes())
            .await
            .unwrap_or_else(|error| panic!("wait for {operation}: {error}"));
        assert_eq!(
            next_line(stdout, operation).await,
            format!("CHANGES {replica}"),
            "expected change notification for {operation}"
        );
        stdin
            .write_all(format!("CHANGES {replica}\n").as_bytes())
            .await
            .unwrap_or_else(|error| panic!("drain {operation}: {error}"));
        let drained = drain_events(stdout, operation).await;
        if drained
            .iter()
            .any(|line| reports_path_or_ancestor(line, expected))
        {
            return;
        }
    }
}

/// Issue `WAIT`/`CHANGES` until the marker path is drained, returning every
/// path reported along the way. Writing a later same-watch marker guarantees
/// the change under test was already delivered, so callers can assert over
/// the complete drained set without racing the backend.
pub async fn drain_until_marker(
    stdin: &mut ChildStdin,
    stdout: &mut StdoutLines,
    replica: &str,
    marker: &str,
    operation: &str,
) -> Vec<String> {
    let mut drained = Vec::new();
    loop {
        stdin
            .write_all(format!("WAIT {replica}\n").as_bytes())
            .await
            .unwrap_or_else(|error| panic!("wait for {operation} marker: {error}"));
        assert_eq!(
            next_line(stdout, operation).await,
            format!("CHANGES {replica}"),
            "expected change notification for {operation} marker"
        );
        stdin
            .write_all(format!("CHANGES {replica}\n").as_bytes())
            .await
            .unwrap_or_else(|error| panic!("drain {operation} marker: {error}"));
        let mut saw_marker = false;
        for line in drain_events(stdout, operation).await {
            saw_marker |= reports_path_or_ancestor(&line, marker);
            drained.push(line);
        }
        if saw_marker {
            return drained;
        }
    }
}

/// Like [`drain_until_marker`] but keeps draining until BOTH the expected
/// path and the marker have been observed across batches. Backends may split
/// a change and the marker into different batches, so returning on the marker
/// alone could end before the expected path arrives; callers then assert the
/// expected path is somewhere in the accumulated drain.
pub async fn drain_until_marker_and_path(
    stdin: &mut ChildStdin,
    stdout: &mut StdoutLines,
    replica: &str,
    marker: &str,
    expected: &str,
    operation: &str,
) -> Vec<String> {
    let mut drained = Vec::new();
    let mut saw_marker = false;
    let mut saw_expected = false;
    loop {
        stdin
            .write_all(format!("WAIT {replica}\n").as_bytes())
            .await
            .unwrap_or_else(|error| panic!("wait for {operation} marker: {error}"));
        assert_eq!(
            next_line(stdout, operation).await,
            format!("CHANGES {replica}"),
            "expected change notification for {operation} marker"
        );
        stdin
            .write_all(format!("CHANGES {replica}\n").as_bytes())
            .await
            .unwrap_or_else(|error| panic!("drain {operation} marker: {error}"));
        for line in drain_events(stdout, operation).await {
            saw_marker |= reports_path_or_ancestor(&line, marker);
            saw_expected |= reports_path_or_ancestor(&line, expected);
            drained.push(line);
        }
        if saw_marker && saw_expected {
            return drained;
        }
    }
}

/// Isolated daemon endpoint: unique runtime socket, log, pidfile, and a
/// marked root, all beneath one workspace-owned base that is removed on drop.
/// Unix-only like [`start_daemon`].
#[cfg(unix)]
pub struct DaemonFixture {
    pub base: PathBuf,
    pub root: PathBuf,
    pub socket: PathBuf,
    pub log: PathBuf,
    pub pid: PathBuf,
}

#[cfg(unix)]
impl DaemonFixture {
    pub fn new(case: &str) -> Self {
        let base = workspace_base(case);
        let root = marked_dir(&base.join("root"));
        let socket = base.join("runtime").join("watchman.sock");
        assert!(
            socket.as_os_str().len() <= SOCKET_PATH_BUDGET,
            "fixture socket path exceeds the AF_UNIX budget: {}",
            socket.display()
        );
        Self {
            // The daemon creates and marks this directory itself; precreating
            // it would deliberately be rejected by its runtime-dir guard.
            socket,
            log: base.join("watchman.log"),
            pid: base.join("watchman.pid"),
            base,
            root,
        }
    }

    /// Spawn the isolated daemon for this fixture's endpoint.
    pub async fn start_daemon(&self) -> Child {
        start_daemon(&self.socket, &self.log, &self.pid).await
    }
}

#[cfg(unix)]
impl Drop for DaemonFixture {
    fn drop(&mut self) {
        let _ignored = std::fs::remove_dir_all(&self.base);
    }
}
