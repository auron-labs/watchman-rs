use std::process::Stdio;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdout, Command};
use unison_fsmonitor::protocol::MAX_LINE_BYTES;

async fn next_line(stdout: &mut BufReader<ChildStdout>) -> String {
    let mut line = String::new();
    match tokio::time::timeout(
        std::time::Duration::from_secs(10),
        stdout.read_line(&mut line),
    )
    .await
    {
        Ok(Ok(_)) if !line.is_empty() => line.trim_end().to_owned(),
        other => panic!("helper stdout closed or stalled: {other:?}"),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn every_v1_command_succeeds_in_a_helper_process() {
    use std::os::unix::fs::symlink;

    let base = std::env::temp_dir().join(format!(
        "unison-fsmonitor-protocol-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time after epoch")
            .as_nanos()
    ));
    let root = base.join("root");
    let target = base.join("target");
    std::fs::create_dir_all(&root).expect("create replica root");
    std::fs::create_dir_all(&target).expect("create link target");
    symlink(&target, root.join("linked")).expect("create followed link");

    let executable = env!("CARGO_BIN_EXE_unison-fsmonitor");
    let input = format!(
        "VERSION 1\nSTART replica {} .\nDEBUG\nDIR .\nLINK linked\nDONE\nWAIT replica\nCHANGES replica\nRESET replica\n",
        root.display()
    );
    let mut child = Command::new(executable)
        .env("UNISON_FSMONITOR_BACKEND", "notify")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start helper");
    child
        .stdin
        .as_mut()
        .expect("child stdin")
        .write_all(input.as_bytes())
        .await
        .expect("write protocol input");
    drop(child.stdin.take());
    let output = child.wait_with_output().await.expect("wait helper");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lines: Vec<_> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(lines.first().map(String::as_str), Some("VERSION 1"));
    assert_eq!(lines.iter().filter(|line| line.as_str() == "OK").count(), 3);
    assert_eq!(lines.last().map(String::as_str), Some("DONE"));
    assert!(lines.iter().all(|line| {
        matches!(
            line.as_str(),
            "VERSION 1" | "OK" | "DONE" | "CHANGES replica" | "RECURSIVE "
        )
    }));
    std::fs::remove_dir_all(base).expect("remove fixture");
}

#[tokio::test]
async fn invalid_state_returns_a_protocol_error() {
    let executable = env!("CARGO_BIN_EXE_unison-fsmonitor");
    let mut child = Command::new(executable)
        .env("UNISON_FSMONITOR_BACKEND", "notify")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start helper");
    child
        .stdin
        .as_mut()
        .expect("child stdin")
        .write_all(b"DIR .\n")
        .await
        .expect("write invalid-state command");
    drop(child.stdin.take());
    let output = child.wait_with_output().await.expect("wait helper");
    assert!(!output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "ERROR invalid%20command%20state\n"
    );
}

#[tokio::test]
async fn every_v1_wrong_arity_is_a_protocol_error_in_a_process() {
    let executable = env!("CARGO_BIN_EXE_unison-fsmonitor");
    for input in [
        b"VERSION\n".as_slice(),
        b"DEBUG extra\n".as_slice(),
        b"START replica /root\n".as_slice(),
        b"DIR\n".as_slice(),
        b"LINK\n".as_slice(),
        b"DONE extra\n".as_slice(),
        b"WAIT\n".as_slice(),
        b"CHANGES\n".as_slice(),
        b"RESET\n".as_slice(),
    ] {
        let mut child = Command::new(executable)
            .env("UNISON_FSMONITOR_BACKEND", "notify")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start helper");
        child
            .stdin
            .as_mut()
            .expect("child stdin")
            .write_all(input)
            .await
            .expect("write wrong-arity input");
        drop(child.stdin.take());
        let output = child.wait_with_output().await.expect("wait helper");
        assert!(!output.status.success(), "input: {input:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "ERROR bad%20command%20arity\n",
            "input: {input:?}"
        );
    }
}

#[tokio::test]
async fn unsupported_version_and_unknown_command_are_protocol_errors_in_a_process() {
    let executable = env!("CARGO_BIN_EXE_unison-fsmonitor");
    for (input, expected) in [
        (
            b"VERSION 2\n".as_slice(),
            "unsupported%20protocol%20version",
        ),
        (b"BOGUS\n".as_slice(), "unknown%20command"),
    ] {
        let mut child = Command::new(executable)
            .env("UNISON_FSMONITOR_BACKEND", "notify")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start helper");
        child
            .stdin
            .as_mut()
            .expect("child stdin")
            .write_all(input)
            .await
            .expect("write invalid command");
        drop(child.stdin.take());
        let output = child.wait_with_output().await.expect("wait helper");
        assert!(!output.status.success(), "input: {input:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!("ERROR {expected}\n"),
            "input: {input:?}"
        );
    }
}

#[tokio::test]
async fn oversized_protocol_lines_and_arguments_are_rejected_in_a_process() {
    let executable = env!("CARGO_BIN_EXE_unison-fsmonitor");
    let oversized_line = format!("DEBUG {}\n", "x".repeat(64 * 1024));
    let oversized_argument = format!("DIR {}\n", "x".repeat(16 * 1024 + 1));
    for (input, expected) in [
        (oversized_line, "line%20exceeds%20maximum%20length"),
        (oversized_argument, "argument%20exceeds%20maximum%20length"),
    ] {
        let mut child = Command::new(executable)
            .env("UNISON_FSMONITOR_BACKEND", "notify")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start helper");
        child
            .stdin
            .as_mut()
            .expect("child stdin")
            .write_all(input.as_bytes())
            .await
            .expect("write oversized protocol input");
        drop(child.stdin.take());
        let output = child.wait_with_output().await.expect("wait helper");
        assert!(!output.status.success());
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!("ERROR {expected}\n")
        );
    }
}

#[tokio::test]
async fn overlong_unterminated_line_is_rejected_before_stdin_closes() {
    let executable = env!("CARGO_BIN_EXE_unison-fsmonitor");
    let mut child = Command::new(executable)
        .env("UNISON_FSMONITOR_BACKEND", "notify")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start helper");
    let mut stdin = child.stdin.take().expect("child stdin");
    stdin
        .write_all(&vec![b'x'; MAX_LINE_BYTES + 1])
        .await
        .expect("write overlong protocol input");

    let status = match tokio::time::timeout(std::time::Duration::from_secs(1), child.wait()).await {
        Ok(status) => status.expect("wait helper"),
        Err(_) => {
            child.kill().await.expect("kill stuck helper");
            let _ = child.wait().await;
            panic!("helper buffered an overlong unterminated line");
        }
    };
    drop(stdin);

    let mut stdout = Vec::new();
    child
        .stdout
        .take()
        .expect("child stdout")
        .read_to_end(&mut stdout)
        .await
        .expect("read helper stdout");
    assert!(!status.success());
    assert_eq!(stdout, b"ERROR line%20exceeds%20maximum%20length\n");
}

#[tokio::test]
async fn version_start_changes_and_reset_keep_stdout_protocol_only() {
    let executable = env!("CARGO_BIN_EXE_unison-fsmonitor");
    let mut child = Command::new(executable)
        .env("UNISON_FSMONITOR_BACKEND", "notify")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start helper");
    let mut stdin = child.stdin.take().expect("child stdin");
    let root = std::env::current_dir().expect("current directory");
    let input = format!(
        "VERSION 1\nSTART replica {} .\nDEBUG\nCHANGES replica\nRESET replica\n",
        root.display()
    );
    stdin
        .write_all(input.as_bytes())
        .await
        .expect("write protocol input");
    drop(stdin);
    let mut stdout = String::new();
    child
        .stdout
        .take()
        .expect("child stdout")
        .read_to_string(&mut stdout)
        .await
        .expect("read stdout");
    let output = child.wait_with_output().await.expect("wait helper");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.first(), Some(&"VERSION 1"));
    assert_eq!(lines.get(1), Some(&"OK"));
    assert_eq!(lines.last(), Some(&"DONE"));
    assert!(
        lines
            .iter()
            .all(|line| matches!(*line, "VERSION 1" | "OK" | "DONE")
                || line.starts_with("RECURSIVE "))
    );
}

#[tokio::test]
async fn malformed_input_returns_protocol_error_and_fails() {
    let executable = env!("CARGO_BIN_EXE_unison-fsmonitor");
    let output = Command::new(executable)
        .env("UNISON_FSMONITOR_BACKEND", "notify")
        .stdin(Stdio::piped())
        .output()
        .await
        .expect("start helper without input");
    assert!(output.status.success());

    let mut child = Command::new(executable)
        .env("UNISON_FSMONITOR_BACKEND", "notify")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start helper");
    child
        .stdin
        .as_mut()
        .expect("child stdin")
        .write_all(b"START %GG /tmp .\n")
        .await
        .expect("write invalid protocol input");
    drop(child.stdin.take());
    let output = child.wait_with_output().await.expect("wait helper");
    assert!(!output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "ERROR invalid%20percent%20encoding\n"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn two_replicas_wait_cancellation_and_live_events_in_a_process() {
    let base = std::env::temp_dir().join(format!(
        "unison-fsmonitor-race-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time after epoch")
            .as_nanos()
    ));
    let root_one = base.join("one");
    let root_two = base.join("two");
    std::fs::create_dir_all(&root_one).expect("create first root");
    std::fs::create_dir_all(&root_two).expect("create second root");

    let executable = env!("CARGO_BIN_EXE_unison-fsmonitor");
    let mut child = Command::new(executable)
        .env("UNISON_FSMONITOR_BACKEND", "notify")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start helper");
    let mut stdin = child.stdin.take().expect("child stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("child stdout"));

    stdin
        .write_all(
            format!(
                "VERSION 1\nSTART one {} .\nSTART two {} .\nWAIT one\nRESET one\n",
                root_one.display(),
                root_two.display()
            )
            .as_bytes(),
        )
        .await
        .expect("write session commands");
    assert_eq!(next_line(&mut stdout).await, "VERSION 1");
    assert_eq!(next_line(&mut stdout).await, "OK");
    assert_eq!(next_line(&mut stdout).await, "OK");

    // RESET cleared the pending WAIT for "one" and removed its watches, so
    // this write must never produce a CHANGES line for "one".
    std::fs::write(root_one.join("ignored"), b"1").expect("write ignored file");
    stdin
        .write_all(b"WAIT two\n")
        .await
        .expect("write wait command");
    std::fs::write(root_two.join("my file"), b"2").expect("write changed file");
    assert_eq!(next_line(&mut stdout).await, "CHANGES two");

    stdin
        .write_all(b"CHANGES two\nRESET two\n")
        .await
        .expect("write drain and reset commands");
    drop(stdin);
    let mut rest = String::new();
    stdout
        .read_to_string(&mut rest)
        .await
        .expect("read remaining stdout");
    let output = child.wait_with_output().await.expect("wait helper");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lines: Vec<&str> = rest.lines().collect();
    assert!(
        lines.contains(&"RECURSIVE my%20file"),
        "expected percent-encoded changed path, got: {lines:?}"
    );
    assert_eq!(lines.last(), Some(&"DONE"));
    assert!(!rest.contains("one"), "cancelled replica leaked: {rest}");
    std::fs::remove_dir_all(base).expect("remove fixture");
}

#[tokio::test]
async fn version_and_debug_do_not_initialize_a_backend() {
    let executable = env!("CARGO_BIN_EXE_unison-fsmonitor");
    let mut child = Command::new(executable)
        .env("UNISON_FSMONITOR_BACKEND", "watchman")
        .env("UNISON_FSMONITOR_WATCHMAN", "/definitely/no/watchman")
        .env("WATCHMAN_SOCK", "/definitely/no/watchman.sock")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start helper");
    child
        .stdin
        .as_mut()
        .expect("child stdin")
        .write_all(b"VERSION 1\nDEBUG\n")
        .await
        .expect("write version and debug commands");
    drop(child.stdin.take());
    let output = child.wait_with_output().await.expect("wait helper");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Backend selection is lazy, so VERSION and DEBUG answer without ever
    // touching the unavailable forced backend.
    assert_eq!(String::from_utf8_lossy(&output.stdout), "VERSION 1\n");
}

#[tokio::test]
async fn broken_stdout_terminates_the_helper() {
    let executable = env!("CARGO_BIN_EXE_unison-fsmonitor");
    let mut child = Command::new(executable)
        .env("UNISON_FSMONITOR_BACKEND", "notify")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start helper");
    // Close the read end: the next response write hits EPIPE and the checked
    // writer must terminate the process rather than log and continue.
    drop(child.stdout.take());
    child
        .stdin
        .as_mut()
        .expect("child stdin")
        .write_all(b"VERSION 1\n")
        .await
        .expect("write version command");
    drop(child.stdin.take());
    let output = child.wait_with_output().await.expect("wait helper");
    assert!(!output.status.success());
}

#[tokio::test]
async fn auto_without_watchman_falls_back_to_native_notifications() {
    let executable = env!("CARGO_BIN_EXE_unison-fsmonitor");
    let root = std::env::current_dir().expect("current directory");
    let input = format!("START replica {} .\n", root.display());
    let output = Command::new(executable)
        .env("UNISON_FSMONITOR_BACKEND", "auto")
        .env("UNISON_FSMONITOR_WATCHMAN", "/definitely/no/watchman")
        .env("WATCHMAN_SOCK", "/definitely/no/watchman.sock")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start helper");
    let mut child = output;
    child
        .stdin
        .as_mut()
        .expect("child stdin")
        .write_all(input.as_bytes())
        .await
        .expect("write start command");
    drop(child.stdin.take());
    let output = child.wait_with_output().await.expect("wait helper");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "OK\n");
}

#[tokio::test]
async fn forced_watchman_does_not_fall_back_after_start() {
    let executable = env!("CARGO_BIN_EXE_unison-fsmonitor");
    let root = std::env::current_dir().expect("current directory");
    let input = format!("START replica {} .\n", root.display());
    let output = Command::new(executable)
        .env("UNISON_FSMONITOR_BACKEND", "watchman")
        .env("UNISON_FSMONITOR_WATCHMAN", "/definitely/no/watchman")
        .env("WATCHMAN_SOCK", "/definitely/no/watchman.sock")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start helper");
    let mut child = output;
    child
        .stdin
        .as_mut()
        .expect("child stdin")
        .write_all(input.as_bytes())
        .await
        .expect("write start command");
    drop(child.stdin.take());
    let output = child.wait_with_output().await.expect("wait helper");
    assert!(!output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "ERROR backend%20error\n"
    );
}
