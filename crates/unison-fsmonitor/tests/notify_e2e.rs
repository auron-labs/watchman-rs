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

    std::fs::create_dir_all(first.join("nested/tree")).expect("create nested tree");
    std::fs::write(first.join("nested/tree/file.txt"), b"nested").expect("create nested file");
    stdin
        .write_all(b"WAIT first\n")
        .await
        .expect("wait for nested tree");
    assert_eq!(next_line(&mut stdout).await, "CHANGES first");
    stdin
        .write_all(b"CHANGES first\n")
        .await
        .expect("drain nested tree");
    assert_drain_contains(&mut stdout, "nested/tree/file.txt").await;

    // notify may send the two rename paths as separate backend events. Drain
    // through a later same-watch marker so this assertion covers the complete
    // rename notification without accepting the old path by itself.
    let renamed = first.join("renamed.txt");
    let marker = first.join("rename-marker.txt");
    std::fs::rename(&tracked, &renamed).expect("rename tracked file");
    std::fs::write(&marker, b"marker").expect("write rename marker");
    let drained = drain_until_marker(&mut stdin, &mut stdout, "first", "rename-marker.txt").await;
    assert!(
        drained
            .iter()
            .any(|line| reports_path_or_ancestor(line, "renamed.txt")),
        "expected renamed.txt, an ancestor, or a conservative root rescan before the rename marker; drained {drained:?}"
    );

    let deletion_marker = first.join("deletion-marker.txt");
    std::fs::remove_file(&renamed).expect("delete renamed file");
    std::fs::write(&deletion_marker, b"marker").expect("write deletion marker");
    let drained = drain_until_marker(&mut stdin, &mut stdout, "first", "deletion-marker.txt").await;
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
    let mut saw_expected = false;
    let mut drained = Vec::new();
    loop {
        let line = next_line(stdout).await;
        if line == "DONE" {
            break;
        }
        drained.push(line.clone());
        saw_expected |= reports_path_or_ancestor(&line, expected);
    }
    assert!(
        saw_expected,
        "expected {expected:?}, an ancestor, or a conservative root rescan; drained {drained:?}"
    );
}

async fn drain_until_marker(
    stdin: &mut tokio::process::ChildStdin,
    stdout: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    replica: &str,
    marker: &str,
) -> Vec<String> {
    let mut drained = Vec::new();
    loop {
        stdin
            .write_all(format!("WAIT {replica}\n").as_bytes())
            .await
            .expect("wait for marker");
        assert_eq!(next_line(stdout).await, format!("CHANGES {replica}"));
        stdin
            .write_all(format!("CHANGES {replica}\n").as_bytes())
            .await
            .expect("drain marker event");
        let mut saw_marker = false;
        loop {
            let line = next_line(stdout).await;
            if line == "DONE" {
                break;
            }
            saw_marker |= reports_path_or_ancestor(&line, marker);
            drained.push(line);
        }
        if saw_marker {
            return drained;
        }
    }
}

fn reports_path_or_ancestor(line: &str, expected: &str) -> bool {
    line.strip_prefix("RECURSIVE ").is_some_and(|value| {
        let value = std::path::Path::new(value);
        value.as_os_str().is_empty() || std::path::Path::new(expected).starts_with(value)
    })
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
