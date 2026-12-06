#![cfg(test)]
#![cfg(unix)]

use std::path::PathBuf;
use std::time::Duration;

use tokio::time::timeout;

mod common;

use common::{
    DaemonFixture, Helper, arg, exercise_file_and_missing_routes, exercise_mutations,
    helper_command,
};
use unison_fsmonitor::backend::{Backend, BackendEvent, BackendWatch, TaggedBackendEvent};
use unison_fsmonitor::watchman_backend::{RecoveryLimits, WatchmanBackend};
use watchman_client::Connector;

const EVENT_TIMEOUT: Duration = Duration::from_secs(60);

fn watchman_helper(fixture: &DaemonFixture) -> Helper {
    let mut command = helper_command("watchman");
    command.env("WATCHMAN_SOCK", &fixture.socket);
    Helper::start(command)
}

async fn connect_backend(fixture: &DaemonFixture, limits: RecoveryLimits) -> WatchmanBackend {
    WatchmanBackend::connect(Connector::new().unix_domain_socket(&fixture.socket), limits)
        .await
        .expect("connect Watchman backend")
}

async fn watch(backend: &mut WatchmanBackend, path: PathBuf) -> BackendWatch {
    backend.watch(path).await.expect("register watch")
}

async fn next_matching(
    backend: &mut WatchmanBackend,
    operation: &str,
    wanted: impl Fn(&TaggedBackendEvent) -> bool,
) -> TaggedBackendEvent {
    loop {
        let event = timeout(EVENT_TIMEOUT, backend.next_event())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {operation}"))
            .unwrap_or_else(|| panic!("Watchman backend event stream closed during {operation}"));
        if wanted(&event) {
            return event;
        }
    }
}

#[tokio::test]
async fn watchman_backend_recovers_after_a_daemon_restart() {
    let fixture = DaemonFixture::new();
    let mut daemon = fixture.start_daemon().await;
    let mut helper = watchman_helper(&fixture);

    helper
        .send(&format!("START replica {} .\n", arg(&fixture.root)))
        .await;
    helper.expect("OK", "initial watch acknowledgement").await;
    std::fs::write(fixture.root.join("changed.txt"), b"changed").expect("write changed file");
    helper.send("DONE\n").await;
    helper
        .drain_through("replica", &["changed.txt"], "change before restart")
        .await;

    fixture.stop_daemon(&mut daemon).await;
    daemon = fixture.start_daemon().await;
    helper.send("WAIT replica\n").await;
    helper
        .expect("CHANGES replica", "recovery notification")
        .await;
    helper.send("CHANGES replica\nRESET replica\n").await;
    helper.expect("RECURSIVE ", "recovery root rescan").await;
    helper.expect("DONE", "recovery drain completion").await;
    helper.finish().await.assert_success();
    fixture.stop_daemon(&mut daemon).await;
}

#[tokio::test]
async fn watchman_backend_recovers_when_nested_watch_path_is_deleted() {
    let fixture = DaemonFixture::new();
    let nested = fixture.root.join("nested/tree");
    std::fs::create_dir_all(&nested).expect("create nested watch path");
    let mut daemon = fixture.start_daemon().await;
    let mut backend = connect_backend(&fixture, RecoveryLimits::default()).await;
    watch(&mut backend, fixture.root.clone()).await;
    let nested_watch = watch(&mut backend, nested.clone()).await;

    let marker = nested.join("before-delete-marker.txt");
    std::fs::write(&marker, b"marker").expect("write pre-delete marker");
    next_matching(&mut backend, "nested watch marker", |event| {
        event.watch == Some(nested_watch)
            && matches!(&event.event, BackendEvent::Changed(path) if path == &marker)
    })
    .await;

    std::fs::remove_dir_all(&nested).expect("delete nested watch path");
    fixture.stop_daemon(&mut daemon).await;
    daemon = fixture.start_daemon().await;

    let recovered = next_matching(&mut backend, "Watchman recovery", |event| {
        event.watch.is_none()
    })
    .await;
    assert_eq!(
        recovered.event,
        BackendEvent::RescanRequired(PathBuf::new()),
        "recovery must request a conservative whole-replica rescan"
    );

    let recreated_file = nested.join("recreated/file.txt");
    std::fs::create_dir_all(recreated_file.parent().expect("recreated parent"))
        .expect("recreate nested watch path");
    std::fs::write(&recreated_file, b"after restart").expect("write recreated file");
    next_matching(&mut backend, "recreated nested watch change", |event| {
        event.watch == Some(nested_watch)
            && matches!(&event.event, BackendEvent::Changed(path) if path == &recreated_file)
    })
    .await;
    backend
        .shutdown()
        .await
        .expect("shutdown recovered backend");
    fixture.stop_daemon(&mut daemon).await;
}

/// Recovery runs while the helper keeps serving stdin, and ends the session
/// with a protocol error once the default schedule is exhausted.
#[tokio::test]
async fn stdin_is_served_while_watchman_recovery_is_pending() {
    let fixture = DaemonFixture::new();
    let mut daemon = fixture.start_daemon().await;
    let mut helper = watchman_helper(&fixture);

    helper
        .send(&format!("START replica {} .\n", arg(&fixture.root)))
        .await;
    helper.expect("OK", "initial watch acknowledgement").await;
    fixture.stop_daemon(&mut daemon).await;
    // The default schedule sleeps 2.6s in total, so recovery is still pending.
    tokio::time::sleep(Duration::from_millis(500)).await;
    helper.send("VERSION 1\n").await;
    helper.expect("VERSION 1", "reply during recovery").await;
    helper
        .expect("ERROR backend%20error", "fatal recovery error")
        .await;
    assert!(!helper.finish().await.status.success());
}

/// The injected schedule bounds recovery: one immediate attempt against a
/// stopped daemon ends in a terminal failure instead of waiting out the
/// default back-off.
/// Files that existed before the watch are not changes. Reporting them would
/// make Unison rescan, re-register its watches and receive them again,
/// never settling.
#[tokio::test]
async fn watchman_backend_reports_only_changes_after_the_watch() {
    let fixture = DaemonFixture::new();
    let mut daemon = fixture.start_daemon().await;
    std::fs::write(fixture.root.join("existing.txt"), b"old").expect("create existing file");
    let mut backend = connect_backend(&fixture, RecoveryLimits::default()).await;
    watch(&mut backend, fixture.root.clone()).await;

    std::fs::write(fixture.root.join("fresh.txt"), b"new").expect("create fresh file");
    let first = timeout(EVENT_TIMEOUT, backend.next_event())
        .await
        .expect("timed out waiting for the first event")
        .expect("Watchman backend event stream closed");
    let root = fixture.root.canonicalize().expect("canonicalize root");
    assert_eq!(first.event, BackendEvent::Changed(root.join("fresh.txt")));
    fixture.stop_daemon(&mut daemon).await;
}

#[tokio::test]
async fn watchman_backend_exhausts_its_injected_recovery_schedule() {
    let fixture = DaemonFixture::new();
    let mut daemon = fixture.start_daemon().await;
    let limits = RecoveryLimits {
        delays: vec![Duration::ZERO],
        ..RecoveryLimits::default()
    };
    let mut backend = connect_backend(&fixture, limits).await;
    watch(&mut backend, fixture.root.clone()).await;

    fixture.stop_daemon(&mut daemon).await;
    let failure = timeout(Duration::from_secs(5), async {
        next_matching(&mut backend, "terminal failure", |event| {
            matches!(event.event, BackendEvent::Failed)
        })
        .await
    })
    .await
    .expect("injected recovery did not exhaust to a fatal failure");
    assert_eq!(failure.watch, None);
}

#[tokio::test]
async fn watchman_backend_reports_directory_metadata_rename_delete_and_nested_changes() {
    let fixture = DaemonFixture::new();
    let mut daemon = fixture.start_daemon().await;
    let mut helper = watchman_helper(&fixture);

    helper
        .send(&format!("START replica {} .\n", arg(&fixture.root)))
        .await;
    helper.expect("OK", "directory acknowledgement").await;

    std::fs::write(fixture.root.join("tracked.txt"), b"created").expect("create tracked file");
    helper
        .drain_through("replica", &["tracked.txt"], "create")
        .await;
    exercise_mutations(&mut helper, "replica", &fixture.root).await;

    helper.send("RESET replica\n").await;
    helper.finish().await.assert_success();
    fixture.stop_daemon(&mut daemon).await;
}

#[tokio::test]
async fn watchman_backend_covers_file_missing_and_followed_link_routes() {
    use std::os::unix::fs::symlink;

    let fixture = DaemonFixture::new();
    let target = fixture.base.join("target");
    std::fs::create_dir_all(&target).expect("create link target");
    std::fs::write(target.join(".watchmanconfig"), "{}\n").expect("write target marker");
    symlink(&target, fixture.root.join("linked")).expect("create followed link");

    let mut daemon = fixture.start_daemon().await;
    let mut helper = watchman_helper(&fixture);

    exercise_file_and_missing_routes(&mut helper, &fixture.root).await;

    helper
        .send(&format!(
            "START link {} .\nLINK linked\nDONE\n",
            arg(&fixture.root)
        ))
        .await;
    helper.expect("OK", "link start acknowledgement").await;
    helper.expect("OK", "link acknowledgement").await;
    // The target's marker may arrive in a later initial subscription batch.
    // A same-watch marker drains all of those batches before the change under
    // test is made.
    std::fs::write(target.join("initial-marker.txt"), b"marker")
        .expect("write initial followed-link marker");
    helper
        .drain_through(
            "link",
            &["linked/initial-marker.txt"],
            "initial followed-link drain",
        )
        .await;
    std::fs::write(target.join("changed.txt"), b"changed").expect("change link target");
    std::fs::write(target.join("changed-marker.txt"), b"marker")
        .expect("write followed-link marker");
    helper
        .drain_through(
            "link",
            &["linked/changed-marker.txt", "linked/changed.txt"],
            "followed-link drain",
        )
        .await;
    helper.send("RESET file\nRESET missing\nRESET link\n").await;
    helper.finish().await.assert_success();
    fixture.stop_daemon(&mut daemon).await;
}
