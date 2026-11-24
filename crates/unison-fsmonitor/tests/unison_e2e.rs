#![cfg(test)]
#![cfg(unix)]

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;

mod common;

use common::{DaemonFixture, prepend_path, stop, watchman_binary};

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
        Some(fixture.daemon.start_daemon().await)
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
    if backend == "watchman" {
        command.env("WATCHMAN_SOCK", &fixture.daemon.socket);
    } else {
        // A successful native run must not be explained by a daemon selected
        // through the ambient environment.
        command.env(
            "WATCHMAN_SOCK",
            fixture.daemon.base.join("no-watchman.sock"),
        );
    }
    let mut child = command.spawn().expect("start Unison repeat watch");

    // Allow Unison to establish its initial archive before submitting the
    // event that proves helper-driven watch mode. The bounded poll below is
    // also the test timeout and the child is stopped on every exit path.
    tokio::time::sleep(Duration::from_secs(2)).await;
    if backend == "watchman" {
        assert_watchman_backend_selected(&fixture).await;
    }
    std::fs::write(fixture.left.join("changed.txt"), b"changed").expect("write source change");
    let target = fixture.right.join("changed.txt");
    let synchronized = tokio::task::spawn_blocking(move || {
        test_support::poll_until(Duration::from_secs(10), || target.exists())
    })
    .await
    .expect("synchronization poll should not panic");
    stop(&mut child).await;
    if let Some(daemon) = daemon.as_mut() {
        fixture.daemon.stop_daemon(daemon).await;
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
    let output = tokio::time::timeout(
        common::RESPONSE_TIMEOUT,
        Command::new(watchman_binary())
            .args(["--no-spawn", "--output-encoding=json", "watch-list"])
            .env("WATCHMAN_SOCK", &fixture.daemon.socket)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("Watchman watch-list timed out")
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

struct Fixture {
    daemon: DaemonFixture,
    bin: PathBuf,
    home: PathBuf,
    left: PathBuf,
    right: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let daemon = DaemonFixture::new();
        let bin = daemon.base.join("bin");
        let home = daemon.base.join("home");
        let left = daemon.base.join("left");
        let right = daemon.base.join("right");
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
        Self {
            daemon,
            bin,
            home,
            left,
            right,
        }
    }
}
