#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::time::timeout;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watchman_backend_recovers_after_restart_and_reset_removes_the_subscription() {
    let fixture = Fixture::new();
    let mut daemon = start_daemon(&fixture).await;
    let helper_bin = env!("CARGO_BIN_EXE_unison-fsmonitor");
    let mut helper = Command::new(helper_bin)
        .env("UNISON_FSMONITOR_BACKEND", "watchman")
        .env("WATCHMAN_SOCK", &fixture.socket)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start helper");
    let mut stdin = helper.stdin.take().expect("helper stdin");
    let stdout = helper.stdout.take().expect("helper stdout");
    let mut stdout = BufReader::new(stdout).lines();

    stdin
        .write_all(format!("START replica {} .\n", fixture.root.display()).as_bytes())
        .await
        .expect("start watchman watch");
    assert_eq!(
        next_line(&mut stdout, "initial watch acknowledgement").await,
        "OK"
    );
    std::fs::write(fixture.root.join("changed.txt"), b"changed").expect("write changed file");
    stdin
        .write_all(b"DONE\nWAIT replica\n")
        .await
        .expect("finish scan and observe the already-written change");
    assert_eq!(
        next_line(&mut stdout, "change notification").await,
        "CHANGES replica"
    );
    stdin
        .write_all(b"CHANGES replica\n")
        .await
        .expect("drain change");
    let mut saw_change = false;
    loop {
        let line = next_line(&mut stdout, "change drain").await;
        if line == "DONE" {
            break;
        }
        saw_change |= line == "RECURSIVE changed.txt" || line == "RECURSIVE ";
    }
    assert!(
        saw_change,
        "expected changed file or conservative root rescan"
    );
    stop(&mut daemon).await;
    let _ignored = std::fs::remove_file(&fixture.socket);
    daemon = start_daemon(&fixture).await;
    stdin
        .write_all(b"WAIT replica\n")
        .await
        .expect("observe recovery after restart");
    assert_eq!(
        next_line(&mut stdout, "recovery notification").await,
        "CHANGES replica"
    );
    stdin
        .write_all(b"CHANGES replica\nRESET replica\n")
        .await
        .expect("drain recovered state and reset subscription");
    assert_eq!(
        next_line(&mut stdout, "recovery root rescan").await,
        "RECURSIVE "
    );
    assert_eq!(
        next_line(&mut stdout, "recovery drain completion").await,
        "DONE"
    );
    drop(stdin);
    let output = helper.wait_with_output().await.expect("wait helper");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    stop(&mut daemon).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watchman_backend_reports_error_after_recovery_is_exhausted() {
    let fixture = Fixture::new();
    let mut daemon = start_daemon(&fixture).await;
    let helper_bin = env!("CARGO_BIN_EXE_unison-fsmonitor");
    let mut helper = Command::new(helper_bin)
        .env("UNISON_FSMONITOR_BACKEND", "watchman")
        .env("WATCHMAN_SOCK", &fixture.socket)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start helper");
    let mut stdin = helper.stdin.take().expect("helper stdin");
    let stdout = helper.stdout.take().expect("helper stdout");
    let mut stdout = BufReader::new(stdout).lines();

    stdin
        .write_all(format!("START replica {} .\n", fixture.root.display()).as_bytes())
        .await
        .expect("start watchman watch");
    assert_eq!(
        next_line(&mut stdout, "initial watch acknowledgement").await,
        "OK"
    );
    stop(&mut daemon).await;
    let _ignored = std::fs::remove_file(&fixture.socket);
    stdin
        .write_all(b"WAIT replica\n")
        .await
        .expect("wait through disconnected backend");
    assert_eq!(
        next_line(&mut stdout, "fatal recovery error").await,
        "ERROR backend%20error"
    );
    drop(stdin);
    let output = helper.wait_with_output().await.expect("wait helper");
    assert!(
        !output.status.success(),
        "helper unexpectedly succeeded after exhausted recovery"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watchman_backend_reports_directory_metadata_rename_delete_and_nested_changes() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    let mut daemon = start_daemon(&fixture).await;
    let helper_bin = env!("CARGO_BIN_EXE_unison-fsmonitor");
    let mut helper = Command::new(helper_bin)
        .env("UNISON_FSMONITOR_BACKEND", "watchman")
        .env("WATCHMAN_SOCK", &fixture.socket)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start helper");
    let mut stdin = helper.stdin.take().expect("helper stdin");
    let stdout = helper.stdout.take().expect("helper stdout");
    let mut stdout = BufReader::new(stdout).lines();

    stdin
        .write_all(format!("START replica {} .\n", fixture.root.display()).as_bytes())
        .await
        .expect("start directory watch");
    assert_eq!(
        next_line(&mut stdout, "directory acknowledgement").await,
        "OK"
    );
    // A fresh Watchman subscription may include the fixture's root marker.
    stdin
        .write_all(b"CHANGES replica\n")
        .await
        .expect("drain initial state");
    drain(&mut stdout, "initial directory drain").await;

    let tracked = fixture.root.join("tracked.txt");
    std::fs::write(&tracked, b"created").expect("create tracked file");
    wait_and_drain(&mut stdin, &mut stdout, "tracked.txt", "create").await;

    let mut permissions = std::fs::metadata(&tracked)
        .expect("read tracked metadata")
        .permissions();
    permissions.set_mode(0o600);
    std::fs::set_permissions(&tracked, permissions).expect("change tracked metadata");
    wait_and_drain(&mut stdin, &mut stdout, "tracked.txt", "metadata").await;

    let renamed = fixture.root.join("renamed.txt");
    std::fs::rename(&tracked, &renamed).expect("rename tracked file");
    wait_and_drain(&mut stdin, &mut stdout, "renamed.txt", "rename").await;

    std::fs::remove_file(&renamed).expect("delete renamed file");
    wait_and_drain(&mut stdin, &mut stdout, "renamed.txt", "delete").await;

    std::fs::create_dir_all(fixture.root.join("nested/tree")).expect("create nested tree");
    std::fs::write(fixture.root.join("nested/tree/file.txt"), b"nested")
        .expect("create nested file");
    wait_and_drain(
        &mut stdin,
        &mut stdout,
        "nested/tree/file.txt",
        "nested create",
    )
    .await;

    stdin
        .write_all(b"RESET replica\n")
        .await
        .expect("reset directory watch");
    drop(stdin);
    let output = helper.wait_with_output().await.expect("wait helper");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    stop(&mut daemon).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watchman_backend_covers_file_missing_and_followed_link_routes() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new();
    let target = fixture.base.join("target");
    std::fs::create_dir_all(&target).expect("create link target");
    std::fs::write(target.join(".watchmanconfig"), "{}\n").expect("write target marker");
    symlink(&target, fixture.root.join("linked")).expect("create followed link");
    let watched = fixture.root.join("watched.txt");
    std::fs::write(&watched, b"before").expect("create file-root target");

    let mut daemon = start_daemon(&fixture).await;
    let helper_bin = env!("CARGO_BIN_EXE_unison-fsmonitor");
    let mut helper = Command::new(helper_bin)
        .env("UNISON_FSMONITOR_BACKEND", "watchman")
        .env("WATCHMAN_SOCK", &fixture.socket)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start helper");
    let mut stdin = helper.stdin.take().expect("helper stdin");
    let stdout = helper.stdout.take().expect("helper stdout");
    let mut stdout = BufReader::new(stdout).lines();

    stdin
        .write_all(format!("START file {} watched.txt\n", fixture.root.display()).as_bytes())
        .await
        .expect("start file-root watch");
    assert_eq!(
        next_line(&mut stdout, "file-root acknowledgement").await,
        "OK"
    );
    std::fs::write(&watched, b"after").expect("modify file-root target");
    stdin
        .write_all(b"WAIT file\n")
        .await
        .expect("wait for file-root change");
    assert_eq!(
        next_line(&mut stdout, "file-root notification").await,
        "CHANGES file"
    );
    stdin
        .write_all(b"CHANGES file\n")
        .await
        .expect("drain file-root change");
    assert_drain_contains(&mut stdout, "watched.txt", "file-root drain").await;

    stdin
        .write_all(
            format!(
                "START missing {} nested/appearing.txt\n",
                fixture.root.display()
            )
            .as_bytes(),
        )
        .await
        .expect("start missing-path watch");
    assert_eq!(
        next_line(&mut stdout, "missing-path acknowledgement").await,
        "OK"
    );
    std::fs::create_dir_all(fixture.root.join("nested")).expect("create missing parent");
    std::fs::write(fixture.root.join("nested/appearing.txt"), b"appeared")
        .expect("create missing path");
    stdin
        .write_all(b"WAIT missing\n")
        .await
        .expect("wait for missing-path change");
    assert_eq!(
        next_line(&mut stdout, "missing-path notification").await,
        "CHANGES missing"
    );
    stdin
        .write_all(b"CHANGES missing\n")
        .await
        .expect("drain missing-path change");
    assert_drain_contains(&mut stdout, "nested/appearing.txt", "missing-path drain").await;

    stdin
        .write_all(
            format!(
                "START link {} .\nLINK linked\nDONE\n",
                fixture.root.display()
            )
            .as_bytes(),
        )
        .await
        .expect("start followed-link watch");
    assert_eq!(
        next_line(&mut stdout, "link start acknowledgement").await,
        "OK"
    );
    assert_eq!(next_line(&mut stdout, "link acknowledgement").await, "OK");
    // The target's marker may be delivered as the subscription's initial
    // batch. Drain it before creating the event this assertion is about.
    stdin
        .write_all(b"CHANGES link\n")
        .await
        .expect("drain initial followed-link state");
    drain(&mut stdout, "initial followed-link drain").await;
    std::fs::write(target.join("changed.txt"), b"changed").expect("change link target");
    stdin
        .write_all(b"WAIT link\n")
        .await
        .expect("wait for followed-link change");
    assert_eq!(
        next_line(&mut stdout, "link notification").await,
        "CHANGES link"
    );
    stdin
        .write_all(b"CHANGES link\nRESET file\nRESET missing\nRESET link\n")
        .await
        .expect("drain followed-link change and reset");
    assert_drain_contains(&mut stdout, "linked/changed.txt", "followed-link drain").await;

    drop(stdin);
    let output = helper.wait_with_output().await.expect("wait helper");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    stop(&mut daemon).await;
}

async fn drain(
    stdout: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    operation: &str,
) {
    loop {
        if next_line(stdout, operation).await == "DONE" {
            return;
        }
    }
}

async fn wait_and_drain(
    stdin: &mut tokio::process::ChildStdin,
    stdout: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    expected: &str,
    operation: &str,
) {
    stdin
        .write_all(b"WAIT replica\n")
        .await
        .unwrap_or_else(|error| panic!("wait for {operation}: {error}"));
    assert_eq!(
        next_line(stdout, operation).await,
        "CHANGES replica",
        "expected change notification for {operation}"
    );
    stdin
        .write_all(b"CHANGES replica\n")
        .await
        .unwrap_or_else(|error| panic!("drain {operation}: {error}"));
    assert_drain_contains(stdout, expected, operation).await;
}

async fn next_line(
    stdout: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    operation: &str,
) -> String {
    timeout(Duration::from_secs(20), stdout.next_line())
        .await
        .unwrap_or_else(|_| panic!("helper response timeout while waiting for {operation}"))
        .expect("read helper stdout")
        .expect("helper stdout closed")
}

async fn assert_drain_contains(
    stdout: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    expected: &str,
    operation: &str,
) {
    let expected = Path::new(expected);
    let mut accepted = Vec::new();
    let mut path = Some(expected);
    while let Some(current) = path {
        accepted.push(format!("RECURSIVE {}", current.display()));
        path = current
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty());
    }
    let mut saw_expected = false;
    let mut observed = Vec::new();
    loop {
        let line = next_line(stdout, operation).await;
        if line == "DONE" {
            break;
        }
        observed.push(line.clone());
        saw_expected |= accepted.iter().any(|candidate| candidate == &line) || line == "RECURSIVE ";
    }
    assert!(
        saw_expected,
        "expected {expected:?}, an ancestor, or a conservative root rescan; observed {observed:?}"
    );
}

async fn start_daemon(fixture: &Fixture) -> Child {
    let mut child = Command::new(watchman_binary())
        .args([
            "--foreground",
            "--no-save-state",
            "--unix-listener-path",
            fixture.socket.to_str().expect("UTF-8 socket path"),
            "--logfile",
            fixture.log.to_str().expect("UTF-8 log path"),
            "--pidfile",
            fixture.pid.to_str().expect("UTF-8 pid path"),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start daemon");
    for _ in 0..100 {
        if tokio::net::UnixStream::connect(&fixture.socket)
            .await
            .is_ok()
        {
            return child;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    stop(&mut child).await;
    panic!(
        "daemon did not accept connections; log: {}",
        read(&fixture.log)
    );
}

fn watchman_binary() -> PathBuf {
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

async fn stop(child: &mut Child) {
    let _ignored = child.kill().await;
    let _ignored = child.wait().await;
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

struct Fixture {
    base: PathBuf,
    root: PathBuf,
    socket: PathBuf,
    log: PathBuf,
    pid: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        // The daemon rejects socket directories owned by another user. Keep
        // its isolated runtime tree beneath the workspace rather than under
        // a sandbox-provided /tmp whose ownership may be remapped.
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .expect("canonicalize workspace root");
        let base = workspace.join("target").join(format!(
            // Keep the absolute Unix-domain socket path below its platform
            // length limit; the runtime directory and socket suffix add 22
            // bytes after this unique fixture name.
            "ufm-wm-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system time after epoch")
                .as_nanos()
        ));
        let root = base.join("root");
        std::fs::create_dir_all(&root).expect("create fixture root");
        std::fs::write(root.join(".watchmanconfig"), "{}\n").expect("write root marker");
        Self {
            // The daemon creates and marks this directory itself; precreating
            // it would deliberately be rejected by its runtime-dir guard.
            socket: base.join("runtime").join("watchman.sock"),
            log: base.join("watchman.log"),
            pid: base.join("watchman.pid"),
            base,
            root,
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ignored = std::fs::remove_dir_all(&self.base);
    }
}
