use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

mod common;

#[cfg(unix)]
use common::{drain_until_marker_and_path, reports_path_or_ancestor};
use common::{helper_command, next_line, temporary_root, wait_and_drain};

#[tokio::test]
async fn native_backend_reports_a_created_file_to_a_waiter() {
    let root = temporary_root("created-file");
    let mut child = helper_command()
        .env("UNISON_FSMONITOR_BACKEND", "notify")
        .spawn()
        .expect("start helper");
    let mut stdin = child.stdin.take().expect("child stdin");
    let stdout = child.stdout.take().expect("child stdout");
    let mut stdout = BufReader::new(stdout).lines();

    stdin
        .write_all(format!("START replica {} .\n", root.display()).as_bytes())
        .await
        .expect("start native watch");
    assert_eq!(next_line(&mut stdout, "native acknowledgement").await, "OK");
    std::fs::write(root.join("changed.txt"), b"changed").expect("create changed file");
    wait_and_drain(&mut stdin, &mut stdout, "replica", "changed.txt", "create").await;
    stdin
        .write_all(b"RESET replica\n")
        .await
        .expect("reset replica");
    drop(stdin);
    let output = child.wait_with_output().await.expect("wait helper");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::fs::remove_dir_all(root).expect("remove temporary root");
}

#[tokio::test]
async fn auto_backend_falls_back_to_native_before_the_first_watch() {
    let root = temporary_root("auto-fallback");
    let mut child = helper_command()
        .env("WATCHMAN_SOCK", root.join("missing-watchman.sock"))
        .spawn()
        .expect("start helper");
    let mut stdin = child.stdin.take().expect("child stdin");
    let stdout = child.stdout.take().expect("child stdout");
    let mut stdout = BufReader::new(stdout).lines();

    stdin
        .write_all(format!("START replica {} .\n", root.display()).as_bytes())
        .await
        .expect("start auto backend");
    assert_eq!(
        next_line(&mut stdout, "fallback acknowledgement").await,
        "OK"
    );
    std::fs::write(root.join("fallback.txt"), b"changed").expect("create changed file");
    wait_and_drain(
        &mut stdin,
        &mut stdout,
        "replica",
        "fallback.txt",
        "fallback",
    )
    .await;
    stdin
        .write_all(b"RESET replica\n")
        .await
        .expect("reset fallback replica");

    drop(stdin);
    let output = child.wait_with_output().await.expect("wait helper");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::fs::remove_dir_all(root).expect("remove temporary root");
}

#[tokio::test]
async fn native_backend_routes_file_and_missing_start_paths_without_duplication() {
    let root = temporary_root("routes");
    let watched = root.join("watched.txt");
    std::fs::write(&watched, b"before").expect("create watched file");
    let mut child = helper_command()
        .env("UNISON_FSMONITOR_BACKEND", "notify")
        .spawn()
        .expect("start helper");
    let mut stdin = child.stdin.take().expect("child stdin");
    let stdout = child.stdout.take().expect("child stdout");
    let mut stdout = BufReader::new(stdout).lines();

    stdin
        .write_all(format!("START file {} watched.txt\n", root.display()).as_bytes())
        .await
        .expect("start file-root watch");
    assert_eq!(
        next_line(&mut stdout, "file-root acknowledgement").await,
        "OK"
    );
    std::fs::write(&watched, b"after").expect("modify watched file");
    wait_and_drain(&mut stdin, &mut stdout, "file", "watched.txt", "file-root").await;

    stdin
        .write_all(format!("START missing {} nested/appearing.txt\n", root.display()).as_bytes())
        .await
        .expect("start missing path watch");
    assert_eq!(
        next_line(&mut stdout, "missing-path acknowledgement").await,
        "OK"
    );
    std::fs::create_dir_all(root.join("nested")).expect("create missing parent");
    std::fs::write(root.join("nested/appearing.txt"), b"appeared").expect("create missing file");
    wait_and_drain(
        &mut stdin,
        &mut stdout,
        "missing",
        "nested/appearing.txt",
        "missing",
    )
    .await;
    stdin
        .write_all(b"RESET file\nRESET missing\n")
        .await
        .expect("reset file and missing replicas");

    drop(stdin);
    let output = child.wait_with_output().await.expect("wait helper");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::fs::remove_dir_all(root).expect("remove temporary root");
}

#[cfg(unix)]
#[tokio::test]
async fn native_backend_reports_common_mutations_and_keeps_replica_drains_independent() {
    use std::os::unix::fs::PermissionsExt;

    let base = temporary_root("common-events");
    let first = base.join("first");
    let second = base.join("second");
    std::fs::create_dir_all(&first).expect("create first replica root");
    std::fs::create_dir_all(&second).expect("create second replica root");
    let mut child = helper_command()
        .env("UNISON_FSMONITOR_BACKEND", "notify")
        .spawn()
        .expect("start helper");
    let mut stdin = child.stdin.take().expect("child stdin");
    let stdout = child.stdout.take().expect("child stdout");
    let mut stdout = BufReader::new(stdout).lines();

    stdin
        .write_all(
            format!(
                "START first {} .\nSTART second {} .\n",
                first.display(),
                second.display()
            )
            .as_bytes(),
        )
        .await
        .expect("start both replicas");
    assert_eq!(next_line(&mut stdout, "first acknowledgement").await, "OK");
    assert_eq!(next_line(&mut stdout, "second acknowledgement").await, "OK");

    let tracked = first.join("tracked.txt");
    let independent = second.join("independent.txt");
    std::fs::write(&tracked, b"created").expect("create tracked file");
    std::fs::write(&independent, b"independent").expect("create independent file");
    wait_and_drain(&mut stdin, &mut stdout, "first", "tracked.txt", "create").await;

    // Draining the first replica must not consume the second replica's
    // independent pending change.
    wait_and_drain(
        &mut stdin,
        &mut stdout,
        "second",
        "independent.txt",
        "independent drain",
    )
    .await;

    let mut permissions = std::fs::metadata(&tracked)
        .expect("read tracked metadata")
        .permissions();
    permissions.set_mode(0o600);
    std::fs::set_permissions(&tracked, permissions).expect("change tracked metadata");
    wait_and_drain(&mut stdin, &mut stdout, "first", "tracked.txt", "metadata").await;

    std::fs::create_dir_all(first.join("nested/tree")).expect("create nested tree");
    std::fs::write(first.join("nested/tree/file.txt"), b"nested").expect("create nested file");
    wait_and_drain(
        &mut stdin,
        &mut stdout,
        "first",
        "nested/tree/file.txt",
        "nested create",
    )
    .await;

    // notify may send the two rename paths as separate backend events. Drain
    // through a later same-watch marker so this assertion covers the complete
    // rename notification without accepting the old path by itself.
    let renamed = first.join("renamed.txt");
    let marker = first.join("rename-marker.txt");
    std::fs::rename(&tracked, &renamed).expect("rename tracked file");
    std::fs::write(&marker, b"marker").expect("write rename marker");
    let drained = drain_until_marker_and_path(
        &mut stdin,
        &mut stdout,
        "first",
        "rename-marker.txt",
        "renamed.txt",
        "rename",
    )
    .await;
    assert!(
        drained
            .iter()
            .any(|line| reports_path_or_ancestor(line, "renamed.txt")),
        "expected renamed.txt, an ancestor, or a conservative root rescan before the rename marker; drained {drained:?}"
    );

    let deletion_marker = first.join("deletion-marker.txt");
    std::fs::remove_file(&renamed).expect("delete renamed file");
    std::fs::write(&deletion_marker, b"marker").expect("write deletion marker");
    let drained = drain_until_marker_and_path(
        &mut stdin,
        &mut stdout,
        "first",
        "deletion-marker.txt",
        "renamed.txt",
        "delete",
    )
    .await;
    assert!(
        drained
            .iter()
            .any(|line| reports_path_or_ancestor(line, "renamed.txt")),
        "expected renamed.txt, an ancestor, or a conservative root rescan before the deletion marker; drained {drained:?}"
    );

    stdin
        .write_all(b"RESET first\nRESET second\n")
        .await
        .expect("reset replicas");

    drop(stdin);
    let output = child.wait_with_output().await.expect("wait helper");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::fs::remove_dir_all(base).expect("remove temporary root");
}

#[cfg(unix)]
#[tokio::test]
async fn native_backend_reports_followed_link_changes_through_the_link_path() {
    use std::os::unix::fs::symlink;

    let base = temporary_root("link");
    let root = base.join("root");
    let target = base.join("target");
    std::fs::create_dir_all(&root).expect("create replica root");
    std::fs::create_dir_all(&target).expect("create link target");
    symlink(&target, root.join("linked")).expect("create link");
    let mut child = helper_command()
        .env("UNISON_FSMONITOR_BACKEND", "notify")
        .spawn()
        .expect("start helper");
    let mut stdin = child.stdin.take().expect("child stdin");
    let stdout = child.stdout.take().expect("child stdout");
    let mut stdout = BufReader::new(stdout).lines();

    stdin
        .write_all(format!("START replica {} .\nLINK linked\nDONE\n", root.display()).as_bytes())
        .await
        .expect("start root and link watches");
    assert_eq!(next_line(&mut stdout, "root acknowledgement").await, "OK");
    assert_eq!(next_line(&mut stdout, "link acknowledgement").await, "OK");
    // Both writes happen before the first WAIT. Draining through a later
    // same-watch marker guarantees the change event was delivered before the
    // assertion runs instead of racing WAIT against the native backend.
    std::fs::write(target.join("changed.txt"), b"changed").expect("change link target");
    std::fs::write(target.join("marker.txt"), b"marker").expect("write link marker");
    let drained = drain_until_marker_and_path(
        &mut stdin,
        &mut stdout,
        "replica",
        "linked/marker.txt",
        "linked/changed.txt",
        "followed link",
    )
    .await;
    assert!(
        drained
            .iter()
            .any(|line| reports_path_or_ancestor(line, "linked/changed.txt")),
        "expected linked/changed.txt, an ancestor, or a conservative root rescan before the link marker; drained {drained:?}"
    );
    stdin
        .write_all(b"RESET replica\n")
        .await
        .expect("reset replica");

    drop(stdin);
    let output = child.wait_with_output().await.expect("wait helper");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::fs::remove_dir_all(base).expect("remove temporary root");
}
