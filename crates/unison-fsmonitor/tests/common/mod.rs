//! Process-level fixtures shared by the unison-fsmonitor test suites. Tests
//! that mutate process environment (`WATCHMAN_SOCK`, `PATH`) run serialized
//! via `--test-threads=1`.
// Every test target compiles this module but uses only part of it.
#![allow(dead_code)]

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Output, Stdio};
use std::time::Duration;

use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::timeout;

/// One bounded deadline for every protocol read, so a stuck helper or daemon
/// fails the test instead of hanging the suite. Generous because a real
/// daemon's first `START` acknowledgement includes watch-project and
/// subscription settle, which can take tens of seconds on a loaded host.
pub const RESPONSE_TIMEOUT: Duration = Duration::from_secs(60);

/// `sockaddr_un.sun_path` holds 108 bytes on Linux (104 on macOS) including
/// the trailing NUL.
const SOCKET_PATH_BUDGET: usize = 100;

pub type StdoutLines = Lines<BufReader<ChildStdout>>;

/// A temporary directory and its canonical path. Backend events and routes
/// share one path namespace only when TMPDIR is not a symlinked spelling
/// (e.g. macOS /var -> /private/var).
pub fn temporary_root() -> (TempDir, PathBuf) {
    let dir = tempfile::Builder::new()
        .prefix("ufm-")
        .tempdir()
        .expect("create temporary root");
    let root = dir.path().canonicalize().expect("canonicalize temp root");
    (dir, root)
}

/// The profile directory (`target/debug`) holding this test executable and the
/// workspace binaries. Derived from the executable so a relocated
/// `CARGO_TARGET_DIR` or `--target` build resolves the same way.
/// The Cargo profile directory (`target/debug`) that holds built binaries.
/// Test executables live in `<profile>/deps/`, or in
/// `<profile>/build/<package>/<hash>/out/` under Cargo's newer build-dir layout.
fn profile_dir() -> PathBuf {
    let executable = std::env::current_exe().expect("current test executable");
    executable
        .ancestors()
        .find(|dir| {
            matches!(
                dir.file_name().and_then(|name| name.to_str()),
                Some("deps" | "build")
            )
        })
        .and_then(Path::parent)
        .expect("target profile directory")
        .to_path_buf()
}

/// A temporary directory beside the build output. The daemon rejects socket
/// directories owned by another user, so isolated runtime trees cannot live
/// in a sandbox-provided /tmp whose ownership may be remapped. A target
/// directory too deep for the AF_UNIX socket limit falls back to the system
/// temporary directory.
pub fn workspace_tempdir() -> TempDir {
    // `/ufm-XXXXXX` plus the fixture's `/runtime/watchman.sock`.
    const SOCKET_SUFFIX_BYTES: usize = 11 + 22;
    let profile = profile_dir();
    let target = profile.parent().expect("target directory");
    let parent = if target.as_os_str().len() + SOCKET_SUFFIX_BYTES <= SOCKET_PATH_BUDGET {
        target.to_path_buf()
    } else {
        std::env::temp_dir()
    };
    tempfile::Builder::new()
        .prefix("ufm-")
        .tempdir_in(parent)
        .expect("create workspace fixture directory")
}

/// Create a directory carrying the `.watchmanconfig` root marker and return
/// its canonical path.
pub fn marked_dir(path: &Path) -> PathBuf {
    std::fs::create_dir_all(path).expect("create marked directory");
    std::fs::write(path.join(".watchmanconfig"), "{}\n").expect("write root marker");
    path.canonicalize().expect("canonicalize marked directory")
}

/// A helper process command with the protocol pipes wired up and the given
/// `UNISON_FSMONITOR_BACKEND`.
pub fn helper_command(backend: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_unison-fsmonitor"));
    command
        .env("UNISON_FSMONITOR_BACKEND", backend)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// Run the helper to completion on `input` with extra environment.
pub async fn run_helper(backend: &str, input: &[u8], env: &[(&str, &str)]) -> Output {
    let mut command = helper_command(backend);
    command.envs(env.iter().copied());
    let mut child = command.spawn().expect("start helper");
    let mut stdin = child.stdin.take().expect("child stdin");
    stdin.write_all(input).await.expect("write protocol input");
    drop(stdin);
    child.wait_with_output().await.expect("wait helper")
}

/// The helper's exit status and everything it printed.
pub struct Finished {
    pub status: ExitStatus,
    pub stdout: Vec<String>,
    pub stderr: String,
}

impl Finished {
    pub fn assert_success(&self) {
        assert!(self.status.success(), "stderr: {}", self.stderr);
    }
}

/// A running helper process driven line by line.
pub struct Helper {
    child: Child,
    stdin: ChildStdin,
    stdout: StdoutLines,
}

impl Helper {
    pub fn start(mut command: Command) -> Self {
        let mut child = command.spawn().expect("start helper");
        let stdin = child.stdin.take().expect("child stdin");
        let stdout = BufReader::new(child.stdout.take().expect("child stdout")).lines();
        Self {
            child,
            stdin,
            stdout,
        }
    }

    pub async fn send(&mut self, text: &str) {
        self.stdin
            .write_all(text.as_bytes())
            .await
            .unwrap_or_else(|error| panic!("write {text:?}: {error}"));
    }

    pub async fn next_line(&mut self, operation: &str) -> String {
        timeout(RESPONSE_TIMEOUT, self.stdout.next_line())
            .await
            .unwrap_or_else(|_| panic!("helper response timeout while waiting for {operation}"))
            .expect("read helper stdout")
            .expect("helper stdout closed")
    }

    pub async fn expect(&mut self, expected: &str, operation: &str) {
        assert_eq!(self.next_line(operation).await, expected, "{operation}");
    }

    /// Read one `CHANGES` batch up to `DONE`, returning the reported lines.
    pub async fn drain_events(&mut self, operation: &str) -> Vec<String> {
        let mut drained = Vec::new();
        loop {
            let line = self.next_line(operation).await;
            if line == "DONE" {
                return drained;
            }
            drained.push(line);
        }
    }

    /// Issue `WAIT`/`CHANGES` until every path in `wanted` has been reported,
    /// by itself, through an ancestor, or through a root rescan. Backends may
    /// split one change across several batches, so a single drain does not
    /// synchronize with them. Passing a later same-watch marker alongside the
    /// path under test guarantees the earlier change was already delivered.
    pub async fn drain_through(&mut self, replica: &str, wanted: &[&str], operation: &str) {
        let mut seen = vec![false; wanted.len()];
        while !seen.iter().all(|seen| *seen) {
            self.send(&format!("WAIT {replica}\n")).await;
            self.expect(&format!("CHANGES {replica}"), operation).await;
            self.send(&format!("CHANGES {replica}\n")).await;
            for line in self.drain_events(operation).await {
                for (path, seen) in wanted.iter().zip(&mut seen) {
                    *seen |= reports_path_or_ancestor(&line, path);
                }
            }
        }
    }

    /// Close stdin, then collect the remaining output and exit status.
    pub async fn finish(self) -> Finished {
        let Self {
            child,
            stdin,
            mut stdout,
        } = self;
        drop(stdin);
        let mut lines = Vec::new();
        while let Some(line) = timeout(RESPONSE_TIMEOUT, stdout.next_line())
            .await
            .expect("helper did not close stdout")
            .expect("read helper stdout")
        {
            lines.push(line);
        }
        let output = child.wait_with_output().await.expect("wait helper");
        Finished {
            status: output.status,
            stdout: lines,
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }
}

/// A `RECURSIVE` report names the expected path, one of its ancestors, or the
/// whole replica (empty path).
fn reports_path_or_ancestor(line: &str, expected: &str) -> bool {
    line.strip_prefix("RECURSIVE ").is_some_and(|value| {
        let value = Path::new(value);
        value.as_os_str().is_empty() || Path::new(expected).starts_with(value)
    })
}

/// Chmod, rename, delete and nested-create changes on `tracked.txt` under
/// `root`, each of which must reach `replica`. The file must already exist
/// and its creation must already be drained.
#[cfg(unix)]
pub async fn exercise_mutations(helper: &mut Helper, replica: &str, root: &Path) {
    use std::os::unix::fs::PermissionsExt;

    let tracked = root.join("tracked.txt");
    std::fs::set_permissions(&tracked, std::fs::Permissions::from_mode(0o600))
        .expect("change tracked metadata");
    helper
        .drain_through(replica, &["tracked.txt"], "metadata")
        .await;

    // Backends may send the two rename paths as separate events. Draining
    // through a later same-watch marker covers the complete rename without
    // accepting the old path by itself.
    std::fs::rename(&tracked, root.join("renamed.txt")).expect("rename tracked file");
    std::fs::write(root.join("rename-marker.txt"), b"marker").expect("write rename marker");
    helper
        .drain_through(replica, &["rename-marker.txt", "renamed.txt"], "rename")
        .await;

    std::fs::remove_file(root.join("renamed.txt")).expect("delete renamed file");
    std::fs::write(root.join("deletion-marker.txt"), b"marker").expect("write deletion marker");
    helper
        .drain_through(replica, &["deletion-marker.txt", "renamed.txt"], "delete")
        .await;

    std::fs::create_dir_all(root.join("nested/tree")).expect("create nested tree");
    std::fs::write(root.join("nested/tree/file.txt"), b"nested").expect("create nested file");
    helper
        .drain_through(replica, &["nested/tree/file.txt"], "nested create")
        .await;
}

/// `START` a replica rooted at an existing file and another rooted at a
/// path that does not exist yet; changes to each must be reported. Leaves
/// both replicas started.
pub async fn exercise_file_and_missing_routes(helper: &mut Helper, root: &Path) {
    let watched = root.join("watched.txt");
    std::fs::write(&watched, b"before").expect("create watched file");
    helper
        .send(&format!("START file {} watched.txt\n", root.display()))
        .await;
    helper.expect("OK", "file-root acknowledgement").await;
    std::fs::write(&watched, b"after").expect("modify watched file");
    helper
        .drain_through("file", &["watched.txt"], "file-root")
        .await;

    helper
        .send(&format!(
            "START missing {} nested/appearing.txt\n",
            root.display()
        ))
        .await;
    helper.expect("OK", "missing-path acknowledgement").await;
    std::fs::create_dir_all(root.join("nested")).expect("create missing parent");
    std::fs::write(root.join("nested/appearing.txt"), b"appeared").expect("create missing file");
    helper
        .drain_through("missing", &["nested/appearing.txt"], "missing")
        .await;
}

/// The workspace daemon binary, building it on first use so process tests can
/// run from a bare `cargo test` invocation.
pub fn watchman_binary() -> PathBuf {
    let binary = profile_dir().join("watchman");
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

pub async fn stop(child: &mut Child) {
    let _ignored = child.kill().await;
    let _ignored = child.wait().await;
}

/// Put a fixture's `bin/` first on PATH for a child process.
pub fn prepend_path(directory: &Path) -> OsString {
    let mut paths = vec![directory.to_path_buf()];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    std::env::join_paths(paths).expect("valid PATH entries")
}

/// Isolated daemon endpoint: a unique runtime socket, log and pidfile beside
/// a marked root, all beneath one directory removed on drop. Unix-only: the
/// daemon listens on a Unix socket, which these tests never use on Windows.
#[cfg(unix)]
pub struct DaemonFixture {
    _dir: TempDir,
    pub base: PathBuf,
    pub root: PathBuf,
    pub socket: PathBuf,
    log: PathBuf,
    pid: PathBuf,
}

#[cfg(unix)]
impl DaemonFixture {
    pub fn new() -> Self {
        let dir = workspace_tempdir();
        let base = dir.path().to_path_buf();
        let root = marked_dir(&base.join("root"));
        // The daemon creates and marks the runtime directory itself;
        // precreating it would be rejected by its runtime-dir guard.
        let socket = base.join("runtime").join("watchman.sock");
        assert!(
            socket.as_os_str().len() <= SOCKET_PATH_BUDGET,
            "fixture socket path exceeds the AF_UNIX budget: {}",
            socket.display()
        );
        Self {
            log: base.join("watchman.log"),
            pid: base.join("watchman.pid"),
            _dir: dir,
            base,
            root,
            socket,
        }
    }

    /// Start the daemon in the foreground and wait until its socket accepts
    /// connections.
    pub async fn start_daemon(&self) -> Child {
        let mut child = Command::new(watchman_binary())
            .args([
                "--foreground",
                "--no-save-state",
                "--unix-listener-path",
                self.socket.to_str().expect("UTF-8 socket path"),
                "--logfile",
                self.log.to_str().expect("UTF-8 log path"),
                "--pidfile",
                self.pid.to_str().expect("UTF-8 pid path"),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("start daemon");
        for _ in 0..100 {
            if tokio::net::UnixStream::connect(&self.socket).await.is_ok() {
                return child;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        stop(&mut child).await;
        panic!(
            "daemon did not accept connections; log: {}",
            std::fs::read_to_string(&self.log).unwrap_or_default()
        );
    }
}
