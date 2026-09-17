#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::process::{Child, Command};

/// A real Unison acceptance test. It is ignored by default because CI must
/// deliberately provide a compatible Unison binary through `UNISON_BIN`.
#[tokio::test]
#[ignore = "requires UNISON_BIN and a local Unison installation"]
async fn repeat_watch_discovers_the_helper_and_synchronizes_a_change() {
    let unison =
        std::env::var_os("UNISON_BIN").expect("UNISON_BIN must name the Unison executable");
    let fixture = Fixture::new();
    let backend = std::env::var("UNISON_FSMONITOR_BACKEND").unwrap_or_else(|_| "notify".into());
    assert!(
        matches!(backend.as_str(), "notify" | "watchman"),
        "real acceptance requires a forced notify or watchman backend"
    );
    let mut daemon = if backend == "watchman" {
        Some(start_watchman(&fixture).await)
    } else {
        None
    };
    let helper = env!("CARGO_BIN_EXE_unison-fsmonitor");
    let helper_link = fixture.bin.join("unison-fsmonitor");
    std::os::unix::fs::symlink(helper, &helper_link).expect("make helper discoverable on PATH");

    let mut command = Command::new(unison);
    command
        .env("HOME", &fixture.home)
        .env("PATH", prepend_path(&fixture.bin))
        .env("UNISON_FSMONITOR_BACKEND", &backend)
        .args([
            fixture.left.to_str().expect("UTF-8 left root"),
            fixture.right.to_str().expect("UTF-8 right root"),
            "-batch",
            "-repeat",
            "watch",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(socket) = fixture.socket.as_ref() {
        command.env("WATCHMAN_SOCK", socket);
    } else {
        // A successful native run must not be explained by a daemon selected
        // through the ambient environment.
        command.env("WATCHMAN_SOCK", fixture.base.join("no-watchman.sock"));
    }
    let mut child = command.spawn().expect("start Unison repeat watch");

    // Allow Unison to establish its initial archive before submitting the
    // event that proves helper-driven watch mode. The bounded polling below
    // is also the test timeout and kills the child on every exit path.
    tokio::time::sleep(Duration::from_secs(2)).await;
    if backend == "watchman" {
        assert_watchman_backend_selected(&fixture).await;
    }
    std::fs::write(fixture.left.join("changed.txt"), b"changed").expect("write source change");
    let target = fixture.right.join("changed.txt");
    let mut synchronized = false;
    for _ in 0..100 {
        if target.exists() {
            synchronized = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    stop(&mut child).await;
    if let Some(daemon) = daemon.as_mut() {
        stop(daemon).await;
    }
    assert!(
        synchronized,
        "Unison did not synchronize the watched file within ten seconds"
    );
}

async fn assert_watchman_backend_selected(fixture: &Fixture) {
    let watched_root = fixture
        .left
        .canonicalize()
        .expect("canonicalize Watchman fixture root");
    let output = Command::new(watchman_binary())
        .args(["--no-spawn", "--output-encoding=json", "watch-list"])
        .env(
            "WATCHMAN_SOCK",
            fixture.socket.as_ref().expect("Watchman fixture socket"),
        )
        .output()
        .await
        .expect("query isolated Watchman daemon");
    assert!(
        output.status.success(),
        "Watchman backend query failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let response = String::from_utf8(output.stdout).expect("Watchman watch-list UTF-8 JSON");
    assert!(
        response.contains(watched_root.to_str().expect("UTF-8 Watchman fixture root")),
        "forced Watchman acceptance did not register its root with the isolated daemon: {response}"
    );
}

async fn start_watchman(fixture: &Fixture) -> Child {
    let socket = fixture.socket.as_ref().expect("Watchman fixture socket");
    let mut child = Command::new(watchman_binary())
        .args([
            "--foreground",
            "--no-save-state",
            "--unix-listener-path",
            socket.to_str().expect("UTF-8 socket path"),
            "--logfile",
            fixture.log.to_str().expect("UTF-8 log path"),
            "--pidfile",
            fixture.pid.to_str().expect("UTF-8 pid path"),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("start Watchman daemon");
    for _ in 0..100 {
        if tokio::net::UnixStream::connect(socket).await.is_ok() {
            return child;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    stop(&mut child).await;
    panic!("Watchman daemon did not accept connections");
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
        .expect("build daemon for Unison acceptance");
    assert!(status.success(), "build daemon for Unison acceptance");
    binary
}

fn prepend_path(directory: &Path) -> std::ffi::OsString {
    let mut paths = vec![directory.to_path_buf()];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    std::env::join_paths(paths).expect("valid PATH entries")
}

async fn stop(child: &mut Child) {
    let _ignored = child.kill().await;
    let _ignored = child.wait().await;
}

struct Fixture {
    base: PathBuf,
    bin: PathBuf,
    home: PathBuf,
    left: PathBuf,
    right: PathBuf,
    socket: Option<PathBuf>,
    log: PathBuf,
    pid: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .expect("canonicalize workspace root");
        let base = workspace.join("target").join(format!(
            "ufm-unison-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system time after epoch")
                .as_nanos()
        ));
        let bin = base.join("bin");
        let home = base.join("home");
        let left = base.join("left");
        let right = base.join("right");
        for path in [&bin, &home, &left, &right] {
            std::fs::create_dir_all(path).expect("create fixture directory");
        }
        // Unison defaults to an OS-specific private state directory: on macOS
        // it is `$HOME/Library/Application Support/Unison`, whose parents it
        // does not create, so an isolated `HOME` makes Unison abort before it
        // ever starts the helper. An existing `$HOME/.unison` takes precedence
        // there and is also the Unix default, keeping the fixture self-contained
        // on every supported host.
        std::fs::create_dir_all(home.join(".unison")).expect("create Unison state directory");
        std::fs::write(left.join(".watchmanconfig"), "{}\n").expect("write left root marker");
        std::fs::write(right.join(".watchmanconfig"), "{}\n").expect("write right root marker");
        let watchman =
            std::env::var("UNISON_FSMONITOR_BACKEND").ok().as_deref() == Some("watchman");
        let socket = watchman.then(|| base.join("runtime").join("watchman.sock"));
        let log = base.join("watchman.log");
        let pid = base.join("watchman.pid");
        Self {
            base,
            bin,
            home,
            left,
            right,
            socket,
            log,
            pid,
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ignored = std::fs::remove_dir_all(&self.base);
    }
}
