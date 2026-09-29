use std::process::Stdio;
use std::time::{SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::time::{Duration, timeout};

#[tokio::test]
async fn native_backend_reports_a_created_file_to_a_waiter() {
    let root = temporary_root("created-file");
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
        .write_all(format!("START replica {} .\n", root.display()).as_bytes())
        .await
        .expect("start native watch");
    assert_eq!(next_line(&mut stdout).await, "OK");
    std::fs::write(root.join("changed.txt"), b"changed").expect("create changed file");
    wait_and_drain(&mut stdin, &mut stdout, "replica", "changed.txt").await;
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
    wait_and_drain(&mut stdin, &mut stdout, "replica", "fallback.txt").await;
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
    wait_and_drain(&mut stdin, &mut stdout, "file", "watched.txt").await;

    stdin
        .write_all(format!("START missing {} nested/appearing.txt\n", root.display()).as_bytes())
        .await
        .expect("start missing path watch");
    assert_eq!(next_line(&mut stdout).await, "OK");
    std::fs::create_dir_all(root.join("nested")).expect("create missing parent");
    std::fs::write(root.join("nested/appearing.txt"), b"appeared").expect("create missing file");
    wait_and_drain(&mut stdin, &mut stdout, "missing", "nested/appearing.txt").await;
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
    wait_and_drain(&mut stdin, &mut stdout, "first", "tracked.txt").await;

    // Draining the first replica must not consume the second replica's
    // independent pending change.
    wait_and_drain(&mut stdin, &mut stdout, "second", "independent.txt").await;

    let mut permissions = std::fs::metadata(&tracked)
        .expect("read tracked metadata")
        .permissions();
    permissions.set_mode(0o600);
    std::fs::set_permissions(&tracked, permissions).expect("change tracked metadata");
    wait_and_drain(&mut stdin, &mut stdout, "first", "tracked.txt").await;

    std::fs::create_dir_all(first.join("nested/tree")).expect("create nested tree");
    std::fs::write(first.join("nested/tree/file.txt"), b"nested").expect("create nested file");
    wait_and_drain(&mut stdin, &mut stdout, "first", "nested/tree/file.txt").await;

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

#[tokio::test]
async fn native_backend_shares_one_watch_across_replicas_and_cleans_up_after_the_last_reset() {
    let root = temporary_root("shared");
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

    // DEBUG enables helper diagnostics on stderr; the backend logs every
    // physical watch registration and teardown there, which is the observable
    // native watch-lifecycle channel this test asserts against. Commands are
    // handled in order, so the VERSION round-trip also guarantees DEBUG was
    // applied before the watches register.
    let stderr = child.stderr.take().expect("child stderr");
    let stderr_log = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let sink = std::sync::Arc::clone(&stderr_log);
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            sink.lock().expect("stderr sink").push(line);
        }
    });
    stdin
        .write_all(b"DEBUG\nVERSION 1\n")
        .await
        .expect("enable helper diagnostics");
    assert_eq!(next_line(&mut stdout).await, "VERSION 1");

    // Two replicas on the same root own one shared physical watch: exactly
    // one backend registration for both STARTs.
    stdin
        .write_all(
            format!(
                "START first {} .\nSTART second {} .\n",
                root.display(),
                root.display()
            )
            .as_bytes(),
        )
        .await
        .expect("start shared-watch replicas");
    assert_eq!(next_line(&mut stdout).await, "OK");
    assert_eq!(next_line(&mut stdout).await, "OK");
    assert_eq!(
        settle_stderr_count(&stderr_log, "added native recursive watch").await,
        1,
        "two replicas on one root must share a single physical watch"
    );
    assert_eq!(
        stderr_count(&stderr_log, "removed native recursive watch"),
        0,
        "no physical watch may be torn down while both owners are live"
    );

    // One backend event reaches each owner's independent pending set.
    std::fs::write(root.join("shared.txt"), b"shared").expect("write shared change");
    wait_and_drain(&mut stdin, &mut stdout, "first", "shared.txt").await;
    wait_and_drain(&mut stdin, &mut stdout, "second", "shared.txt").await;

    // Resetting one owner keeps the shared watch alive for the survivor. The
    // VERSION barrier proves RESET was processed before the survivor write,
    // so the drained event is a live delivery, not a pre-reset pending one.
    stdin
        .write_all(b"RESET first\nVERSION 1\n")
        .await
        .expect("reset first owner");
    assert_eq!(next_line(&mut stdout).await, "VERSION 1");
    assert_eq!(
        settle_stderr_count(&stderr_log, "removed native recursive watch").await,
        0,
        "resetting one owner must keep the shared physical watch"
    );
    std::fs::write(root.join("after-reset.txt"), b"survived").expect("write survivor change");
    wait_and_drain(&mut stdin, &mut stdout, "second", "after-reset.txt").await;

    // Resetting the last owner tears the watch down; a fresh replica on the
    // same root registers a brand-new physical watch.
    stdin
        .write_all(format!("RESET second\nSTART third {} .\n", root.display()).as_bytes())
        .await
        .expect("reset last owner and start replacement replica");
    assert_eq!(next_line(&mut stdout).await, "OK");
    assert_eq!(
        await_stderr_count(&stderr_log, "removed native recursive watch", 1).await,
        1,
        "resetting the last owner must remove the shared physical watch"
    );
    assert_eq!(
        await_stderr_count(&stderr_log, "added native recursive watch", 2).await,
        2,
        "a replacement replica must register a fresh physical watch"
    );
    std::fs::write(root.join("live.txt"), b"live").expect("write live change");
    wait_and_drain(&mut stdin, &mut stdout, "third", "live.txt").await;

    stdin
        .write_all(b"RESET third\nVERSION 1\n")
        .await
        .expect("reset replacement replica");
    assert_eq!(next_line(&mut stdout).await, "VERSION 1");
    assert_eq!(
        await_stderr_count(&stderr_log, "removed native recursive watch", 2).await,
        2,
        "resetting the last replica must leave no physical watches"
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
    // Both writes happen before the first WAIT. Draining through a later
    // same-watch marker guarantees the change event was delivered before the
    // assertion runs instead of racing WAIT against the native backend.
    std::fs::write(target.join("changed.txt"), b"changed").expect("change link target");
    std::fs::write(target.join("marker.txt"), b"marker").expect("write link marker");
    let drained = drain_until_marker(&mut stdin, &mut stdout, "replica", "linked/marker.txt").await;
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
    // FSEvents reports canonical paths, so register the replica root under the
    // same namespace even when TMPDIR is a symlinked spelling such as macOS's
    // /var -> /private/var. Otherwise backend events never match the route.
    root.canonicalize().expect("canonicalize temporary root")
}

/// Issue `WAIT`/`CHANGES` until the expected path, one of its ancestors, or a
/// conservative root rescan is drained. Native notifications can deliver the
/// paths of a single change across several batches, so a lone drain does not
/// synchronize with the backend.
async fn wait_and_drain(
    stdin: &mut tokio::process::ChildStdin,
    stdout: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    replica: &str,
    expected: &str,
) {
    loop {
        stdin
            .write_all(format!("WAIT {replica}\n").as_bytes())
            .await
            .expect("wait for expected change");
        assert_eq!(next_line(stdout).await, format!("CHANGES {replica}"));
        stdin
            .write_all(format!("CHANGES {replica}\n").as_bytes())
            .await
            .expect("drain expected change");
        let mut saw_expected = false;
        loop {
            let line = next_line(stdout).await;
            if line == "DONE" {
                break;
            }
            saw_expected |= reports_path_or_ancestor(&line, expected);
        }
        if saw_expected {
            return;
        }
    }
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

type SharedStderr = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

fn stderr_count(log: &SharedStderr, needle: &str) -> usize {
    log.lock()
        .expect("stderr log")
        .iter()
        .filter(|line| line.contains(needle))
        .count()
}

/// Poll the collected helper stderr until `expected` lines contain `needle`
/// (generous deadline for loaded hosts) and return the final count.
async fn await_stderr_count(log: &SharedStderr, needle: &str, expected: usize) -> usize {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let count = stderr_count(log, needle);
        if count >= expected || std::time::Instant::now() >= deadline {
            return count;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Negative lifecycle assertions run after a protocol barrier, so the
/// offending stderr line — if it existed — is already emitted; a short grace
/// only covers the collector task's read lag.
async fn settle_stderr_count(log: &SharedStderr, needle: &str) -> usize {
    tokio::time::sleep(Duration::from_millis(250)).await;
    stderr_count(log, needle)
}
