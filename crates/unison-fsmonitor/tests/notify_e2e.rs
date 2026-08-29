use std::process::Stdio;
use std::time::{SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::time::{Duration, timeout};

#[tokio::test]
async fn native_backend_reports_a_created_file_to_a_waiter() {
    let root = std::env::temp_dir().join(format!(
        "unison-fsmonitor-notify-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time after epoch")
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).expect("create temporary root");
    let executable = env!("CARGO_BIN_EXE_unison-fsmonitor");
    let mut child = Command::new(executable)
        .env("UNISON_FSMONITOR_BACKEND", "notify")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start helper");
    let mut stdin = child.stdin.take().expect("child stdin");
    let stdout = child.stdout.take().expect("child stdout");
    let mut stdout = BufReader::new(stdout).lines();

    stdin
        .write_all(format!("START replica {} .\nWAIT replica\n", root.display()).as_bytes())
        .await
        .expect("start native watch");
    assert_eq!(next_line(&mut stdout).await, "OK");
    std::fs::write(root.join("changed.txt"), b"changed").expect("create changed file");
    assert_eq!(next_line(&mut stdout).await, "CHANGES replica");
    stdin
        .write_all(b"CHANGES replica\nRESET replica\n")
        .await
        .expect("drain and reset");
    let mut saw_file = false;
    loop {
        let line = next_line(&mut stdout).await;
        if line == "DONE" {
            break;
        }
        saw_file |= line == "RECURSIVE changed.txt" || line == "RECURSIVE ";
    }
    assert!(
        saw_file,
        "expected changed file or conservative root rescan"
    );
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
    let executable = env!("CARGO_BIN_EXE_unison-fsmonitor");
    let mut child = Command::new(executable)
        .env("WATCHMAN_SOCK", root.join("missing-watchman.sock"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start helper");
    let mut stdin = child.stdin.take().expect("child stdin");
    let stdout = child.stdout.take().expect("child stdout");
    let mut stdout = BufReader::new(stdout).lines();

    stdin
        .write_all(format!("START replica {} .\n", root.display()).as_bytes())
        .await
        .expect("start auto backend");
    assert_eq!(next_line(&mut stdout).await, "OK");
    std::fs::write(root.join("fallback.txt"), b"changed").expect("create changed file");
    stdin
        .write_all(b"WAIT replica\n")
        .await
        .expect("wait for native fallback event");
    assert_eq!(next_line(&mut stdout).await, "CHANGES replica");
    stdin
        .write_all(b"CHANGES replica\nRESET replica\n")
        .await
        .expect("drain fallback event and reset");
    assert_drain_contains(&mut stdout, "fallback.txt").await;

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
    let executable = env!("CARGO_BIN_EXE_unison-fsmonitor");
    let mut child = Command::new(executable)
        .env("UNISON_FSMONITOR_BACKEND", "notify")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start helper");
    let mut stdin = child.stdin.take().expect("child stdin");
    let stdout = child.stdout.take().expect("child stdout");
    let mut stdout = BufReader::new(stdout).lines();

    stdin
        .write_all(format!("START file {} watched.txt\n", root.display()).as_bytes())
        .await
        .expect("start file-root watch");
    assert_eq!(next_line(&mut stdout).await, "OK");
    std::fs::write(&watched, b"after").expect("modify watched file");
    stdin
        .write_all(b"WAIT file\n")
        .await
        .expect("wait for file-root change");
    assert_eq!(next_line(&mut stdout).await, "CHANGES file");
    stdin
        .write_all(b"CHANGES file\n")
        .await
        .expect("drain file-root change");
    assert_drain_contains(&mut stdout, "watched.txt").await;

    stdin
        .write_all(format!("START missing {} nested/appearing.txt\n", root.display()).as_bytes())
        .await
        .expect("start missing path watch");
    assert_eq!(next_line(&mut stdout).await, "OK");
    std::fs::create_dir_all(root.join("nested")).expect("create missing parent");
    std::fs::write(root.join("nested/appearing.txt"), b"appeared").expect("create missing file");
    stdin
        .write_all(b"WAIT missing\n")
        .await
        .expect("wait for missing path change");
    assert_eq!(next_line(&mut stdout).await, "CHANGES missing");
    stdin
        .write_all(b"CHANGES missing\nRESET file\nRESET missing\n")
        .await
        .expect("drain missing path change and reset");
    assert_drain_contains(&mut stdout, "nested/appearing.txt").await;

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
    let executable = env!("CARGO_BIN_EXE_unison-fsmonitor");
    let mut child = Command::new(executable)
        .env("UNISON_FSMONITOR_BACKEND", "notify")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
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
    assert_eq!(next_line(&mut stdout).await, "OK");
    assert_eq!(next_line(&mut stdout).await, "OK");

    let tracked = first.join("tracked.txt");
    let independent = second.join("independent.txt");
    std::fs::write(&tracked, b"created").expect("create tracked file");
    std::fs::write(&independent, b"independent").expect("create independent file");
    stdin
        .write_all(b"WAIT first\n")
        .await
        .expect("wait for first create");
    assert_eq!(next_line(&mut stdout).await, "CHANGES first");
    stdin
        .write_all(b"CHANGES first\n")
        .await
        .expect("drain first create");
    assert_drain_contains(&mut stdout, "tracked.txt").await;

    // Draining the first replica must not consume the second replica's
    // independent pending change.
    stdin
        .write_all(b"WAIT second\n")
        .await
        .expect("wait for second create");
    assert_eq!(next_line(&mut stdout).await, "CHANGES second");
    stdin
        .write_all(b"CHANGES second\n")
        .await
        .expect("drain second create");
    assert_drain_contains(&mut stdout, "independent.txt").await;

    let mut permissions = std::fs::metadata(&tracked)
        .expect("read tracked metadata")
        .permissions();
    permissions.set_mode(0o600);
    std::fs::set_permissions(&tracked, permissions).expect("change tracked metadata");
    stdin
        .write_all(b"WAIT first\n")
        .await
        .expect("wait for metadata change");
    assert_eq!(next_line(&mut stdout).await, "CHANGES first");
    stdin
        .write_all(b"CHANGES first\n")
        .await
        .expect("drain metadata change");
    assert_drain_contains(&mut stdout, "tracked.txt").await;

    let renamed = first.join("renamed.txt");
    std::fs::rename(&tracked, &renamed).expect("rename tracked file");
    stdin
        .write_all(b"WAIT first\n")
        .await
        .expect("wait for rename");
    assert_eq!(next_line(&mut stdout).await, "CHANGES first");
    stdin
        .write_all(b"CHANGES first\n")
        .await
        .expect("drain rename");
    assert_drain_contains_any(&mut stdout, &["tracked.txt", "renamed.txt"]).await;

    std::fs::remove_file(&renamed).expect("delete renamed file");
    stdin
        .write_all(b"WAIT first\n")
        .await
        .expect("wait for deletion");
    assert_eq!(next_line(&mut stdout).await, "CHANGES first");
    stdin
        .write_all(b"CHANGES first\n")
        .await
        .expect("drain deletion");
    assert_drain_contains(&mut stdout, "renamed.txt").await;

    std::fs::create_dir_all(first.join("nested/tree")).expect("create nested tree");
    std::fs::write(first.join("nested/tree/file.txt"), b"nested").expect("create nested file");
    stdin
        .write_all(b"WAIT first\n")
        .await
        .expect("wait for nested tree");
    assert_eq!(next_line(&mut stdout).await, "CHANGES first");
    stdin
        .write_all(b"CHANGES first\nRESET first\nRESET second\n")
        .await
        .expect("drain nested tree and reset");
    assert_drain_contains(&mut stdout, "nested/tree/file.txt").await;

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
    let executable = env!("CARGO_BIN_EXE_unison-fsmonitor");
    let mut child = Command::new(executable)
        .env("UNISON_FSMONITOR_BACKEND", "notify")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start helper");
    let mut stdin = child.stdin.take().expect("child stdin");
    let stdout = child.stdout.take().expect("child stdout");
    let mut stdout = BufReader::new(stdout).lines();

    stdin
        .write_all(format!("START replica {} .\nLINK linked\nDONE\n", root.display()).as_bytes())
        .await
        .expect("start root and link watches");
    assert_eq!(next_line(&mut stdout).await, "OK");
    assert_eq!(next_line(&mut stdout).await, "OK");
    std::fs::write(target.join("changed.txt"), b"changed").expect("change link target");
    stdin
        .write_all(b"WAIT replica\nCHANGES replica\nRESET replica\n")
        .await
        .expect("drain link change and reset");
    assert_eq!(next_line(&mut stdout).await, "CHANGES replica");
    assert_drain_contains(&mut stdout, "linked/changed.txt").await;

    drop(stdin);
    let output = child.wait_with_output().await.expect("wait helper");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::fs::remove_dir_all(base).expect("remove temporary root");
}

fn temporary_root(case: &str) -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!(
        "unison-fsmonitor-notify-{case}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time after epoch")
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).expect("create temporary root");
    root
}

async fn assert_drain_contains(
    stdout: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    expected: &str,
) {
    let expected = std::path::Path::new(expected);
    let mut accepted_paths = Vec::new();
    let mut current = Some(expected);
    while let Some(path) = current {
        accepted_paths.push(format!("RECURSIVE {}", path.display()));
        current = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty());
    }
    let mut saw_expected = false;
    loop {
        let line = next_line(stdout).await;
        if line == "DONE" {
            break;
        }
        saw_expected |= accepted_paths.iter().any(|path| path == &line) || line == "RECURSIVE ";
    }
    assert!(
        saw_expected,
        "expected {expected:?}, an ancestor, or a conservative root rescan"
    );
}

async fn assert_drain_contains_any(
    stdout: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    expected: &[&str],
) {
    let expected_paths = expected
        .iter()
        .map(std::path::Path::new)
        .collect::<Vec<_>>();
    let mut saw_expected = false;
    loop {
        let line = next_line(stdout).await;
        if line == "DONE" {
            break;
        }
        saw_expected |= line == "RECURSIVE "
            || expected_paths.iter().any(|path| {
                let relative = line.strip_prefix("RECURSIVE ");
                relative.is_some_and(|value| {
                    let value = std::path::Path::new(value);
                    value == *path || path.starts_with(value)
                })
            });
    }
    assert!(
        saw_expected,
        "expected one of {expected:?}, an ancestor, or a conservative root rescan"
    );
}

async fn next_line(
    stdout: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
) -> String {
    timeout(Duration::from_secs(5), stdout.next_line())
        .await
        .expect("helper response timeout")
        .expect("read helper stdout")
        .expect("helper stdout closed")
}
