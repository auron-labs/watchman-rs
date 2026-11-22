#![cfg(test)]
use std::path::Path;

use tokio::process::Command;

mod common;

use common::{Helper, exercise_file_and_missing_routes, helper_command, temporary_root};

/// A file created after `START` reaches a waiter, whichever way the helper
/// ended up selecting the native backend.
async fn created_file_reaches_a_waiter(command: Command, root: &Path) {
    let mut helper = Helper::start(command);
    helper
        .send(&format!("START replica {} .\n", root.display()))
        .await;
    helper.expect("OK", "start acknowledgement").await;
    std::fs::write(root.join("changed.txt"), b"changed").expect("create changed file");
    helper
        .drain_through("replica", &["changed.txt"], "create")
        .await;
    helper.send("RESET replica\n").await;
    helper.finish().await.assert_success();
}

#[tokio::test]
async fn native_backend_reports_a_created_file_to_a_waiter() {
    let (_dir, root) = temporary_root();
    created_file_reaches_a_waiter(helper_command("notify"), &root).await;
}

#[tokio::test]
async fn auto_backend_falls_back_to_native_before_the_first_watch() {
    let (_dir, root) = temporary_root();
    let mut command = helper_command("auto");
    command.env("WATCHMAN_SOCK", root.join("missing-watchman.sock"));
    created_file_reaches_a_waiter(command, &root).await;
}

#[tokio::test]
async fn native_backend_routes_file_and_missing_start_paths() {
    let (_dir, root) = temporary_root();
    let mut helper = Helper::start(helper_command("notify"));

    exercise_file_and_missing_routes(&mut helper, &root).await;
    helper.send("RESET file\nRESET missing\n").await;
    helper.finish().await.assert_success();
}

#[cfg(unix)]
#[tokio::test]
async fn native_backend_reports_common_mutations_and_keeps_replica_drains_independent() {
    let (_dir, base) = temporary_root();
    let first = base.join("first");
    let second = base.join("second");
    std::fs::create_dir_all(&first).expect("create first replica root");
    std::fs::create_dir_all(&second).expect("create second replica root");
    let mut helper = Helper::start(helper_command("notify"));

    helper
        .send(&format!(
            "START first {} .\nSTART second {} .\n",
            first.display(),
            second.display()
        ))
        .await;
    helper.expect("OK", "first acknowledgement").await;
    helper.expect("OK", "second acknowledgement").await;

    std::fs::write(first.join("tracked.txt"), b"created").expect("create tracked file");
    std::fs::write(second.join("independent.txt"), b"independent")
        .expect("create independent file");
    helper
        .drain_through("first", &["tracked.txt"], "create")
        .await;
    // Draining the first replica must not consume the second replica's
    // independent pending change.
    helper
        .drain_through("second", &["independent.txt"], "independent drain")
        .await;

    common::exercise_mutations(&mut helper, "first", &first).await;
    helper.send("RESET first\nRESET second\n").await;
    helper.finish().await.assert_success();
}

#[tokio::test]
async fn native_backend_keeps_a_shared_watch_alive_for_the_last_replica() {
    let (_dir, root) = temporary_root();
    let mut helper = Helper::start(helper_command("notify"));

    // Two replicas on one root share a physical watch, which must outlive
    // the first RESET and be replaced once the last owner is gone.
    helper
        .send(&format!(
            "START first {0} .\nSTART second {0} .\n",
            root.display()
        ))
        .await;
    helper.expect("OK", "first acknowledgement").await;
    helper.expect("OK", "second acknowledgement").await;

    // One backend event reaches each owner's independent pending set.
    std::fs::write(root.join("shared.txt"), b"shared").expect("write shared change");
    helper
        .drain_through("first", &["shared.txt"], "first owner")
        .await;
    helper
        .drain_through("second", &["shared.txt"], "second owner")
        .await;

    // The VERSION barrier proves RESET was processed before the survivor
    // write, so the drained event is a live delivery, not a pre-reset one.
    helper.send("RESET first\nVERSION 1\n").await;
    helper.expect("VERSION 1", "protocol barrier").await;
    std::fs::write(root.join("after-reset.txt"), b"survived").expect("write survivor change");
    helper
        .drain_through("second", &["after-reset.txt"], "surviving owner")
        .await;

    helper
        .send(&format!("RESET second\nSTART third {} .\n", root.display()))
        .await;
    helper.expect("OK", "replacement acknowledgement").await;
    std::fs::write(root.join("live.txt"), b"live").expect("write live change");
    helper
        .drain_through("third", &["live.txt"], "replacement owner")
        .await;

    helper.send("RESET third\n").await;
    helper.finish().await.assert_success();
}

#[cfg(unix)]
#[tokio::test]
async fn native_backend_reports_followed_link_changes_through_the_link_path() {
    use std::os::unix::fs::symlink;

    let (_dir, base) = temporary_root();
    let root = base.join("root");
    let target = base.join("target");
    std::fs::create_dir_all(&root).expect("create replica root");
    std::fs::create_dir_all(&target).expect("create link target");
    symlink(&target, root.join("linked")).expect("create link");
    let mut helper = Helper::start(helper_command("notify"));

    helper
        .send(&format!(
            "START replica {} .\nLINK linked\nDONE\n",
            root.display()
        ))
        .await;
    helper.expect("OK", "root acknowledgement").await;
    helper.expect("OK", "link acknowledgement").await;
    // Both writes happen before the first WAIT. Draining through the later
    // marker guarantees the change event was delivered rather than racing
    // WAIT against the native backend.
    std::fs::write(target.join("changed.txt"), b"changed").expect("change link target");
    std::fs::write(target.join("marker.txt"), b"marker").expect("write link marker");
    helper
        .drain_through(
            "replica",
            &["linked/marker.txt", "linked/changed.txt"],
            "followed link",
        )
        .await;
    helper.send("RESET replica\n").await;
    helper.finish().await.assert_success();
}
