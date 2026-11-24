#![cfg(test)]
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use unison_fsmonitor::protocol::MAX_LINE_BYTES;

mod common;

#[cfg(unix)]
use common::Helper;
use common::{RESPONSE_TIMEOUT, arg, helper_command, run_helper};
#[cfg(unix)]
use test_support::temp_root;

const NO_WATCHMAN: [(&str, &str); 2] = [
    ("UNISON_FSMONITOR_WATCHMAN", "/definitely/no/watchman"),
    ("WATCHMAN_SOCK", "/definitely/no/watchman.sock"),
];

#[cfg(unix)]
#[tokio::test]
async fn every_v1_command_succeeds_in_a_helper_process() {
    use std::os::unix::fs::symlink;

    let (_dir, base) = temp_root();
    let root = base.join("root");
    let target = base.join("target");
    std::fs::create_dir_all(&root).expect("create replica root");
    std::fs::create_dir_all(&target).expect("create link target");
    symlink(&target, root.join("linked")).expect("create followed link");

    let input = format!(
        "VERSION 1\nSTART replica {} .\nDEBUG\nDIR .\nLINK linked\nDONE\nWAIT replica\nCHANGES replica\nRESET replica\n",
        arg(&root)
    );
    let output = run_helper("notify", input.as_bytes(), &[]).await;
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // WAIT parks until a change; the only other output is the drain, which
    // may carry a rescan of the whole replica.
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<_> = stdout.lines().collect();
    assert_eq!(&lines[..4], ["VERSION 1", "OK", "OK", "OK"]);
    assert_eq!(lines.last(), Some(&"DONE"));
}

/// One row per failure path in `main`: a monitor state error and a parse
/// error. Each variant of the parser's errors is covered by its unit tests.
#[tokio::test]
async fn protocol_errors_are_reported_and_end_the_session() {
    for (input, expected) in [
        ("DIR .\n", "invalid%20command%20state"),
        ("BOGUS\n", "unknown%20command"),
    ] {
        let output = run_helper("notify", input.as_bytes(), &[]).await;
        assert!(!output.status.success(), "input: {input:.40?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!("ERROR {expected}\n"),
            "input: {input:.40?}"
        );
    }
}

#[tokio::test]
async fn empty_input_ends_the_session_successfully() {
    let output = run_helper("notify", b"", &[]).await;
    assert!(output.status.success());
    assert_eq!(output.stdout, [] as [u8; 0]);
}

#[tokio::test]
async fn an_unknown_backend_setting_is_rejected_at_startup() {
    let output = run_helper("bogus", b"VERSION 1\n", &[]).await;
    assert!(!output.status.success());
    assert_eq!(output.stdout, [] as [u8; 0]);
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("UNISON_FSMONITOR_BACKEND"),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn overlong_unterminated_line_is_rejected_before_stdin_closes() {
    let mut child = helper_command("notify").spawn().expect("start helper");
    let mut stdin = child.stdin.take().expect("child stdin");
    stdin
        .write_all(&vec![b'x'; MAX_LINE_BYTES + 1])
        .await
        .expect("write overlong protocol input");

    let status = if let Ok(status) = tokio::time::timeout(RESPONSE_TIMEOUT, child.wait()).await {
        status.expect("wait helper")
    } else {
        child.kill().await.expect("kill stuck helper");
        let _ = child.wait().await;
        panic!("helper buffered an overlong unterminated line");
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

#[cfg(unix)]
#[tokio::test]
async fn reset_cancels_a_replicas_waiter_while_another_replica_keeps_reporting() {
    let (_dir, base) = temp_root();
    let root_one = base.join("one");
    let root_two = base.join("two");
    std::fs::create_dir_all(&root_one).expect("create first root");
    std::fs::create_dir_all(&root_two).expect("create second root");

    let mut helper = Helper::start(helper_command("notify"));
    helper
        .send(&format!(
            "VERSION 1\nSTART one {} .\nSTART two {} .\nWAIT one\nRESET one\nVERSION 1\n",
            arg(&root_one),
            arg(&root_two)
        ))
        .await;
    helper.expect("VERSION 1", "first version").await;
    helper.expect("OK", "first start").await;
    helper.expect("OK", "second start").await;
    // This round-trip proves RESET was processed before the write to the
    // removed replica.
    helper.expect("VERSION 1", "second version").await;

    // RESET cleared the pending WAIT for "one" and removed its watches, so
    // this write must never produce a CHANGES line for "one".
    std::fs::write(root_one.join("ignored"), b"1").expect("write ignored file");
    helper.send("WAIT two\n").await;
    std::fs::write(root_two.join("my file"), b"2").expect("write changed file");
    helper.expect("CHANGES two", "live change").await;

    helper.send("CHANGES two\nRESET two\n").await;
    let finished = helper.finish().await;
    finished.assert_success();
    // FSEvents reports the replica root itself when a child is created,
    // which subsumes the specific path; inotify reports only the file.
    assert!(
        finished
            .stdout
            .iter()
            .any(|line| line == "RECURSIVE my%20file" || line == "RECURSIVE "),
        "expected the changed path or a root-level report, got: {:?}\nstderr: {}",
        finished.stdout,
        finished.stderr
    );
    assert_eq!(finished.stdout.last().map(String::as_str), Some("DONE"));
}

#[tokio::test]
async fn version_and_debug_do_not_initialize_a_backend() {
    let output = run_helper("watchman", b"VERSION 1\nDEBUG\n", &NO_WATCHMAN).await;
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
    let mut child = helper_command("notify").spawn().expect("start helper");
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
async fn forced_watchman_does_not_fall_back_after_start() {
    let root = std::env::current_dir().expect("current directory");
    let input = format!("START replica {} .\n", arg(&root));
    let output = run_helper("watchman", input.as_bytes(), &NO_WATCHMAN).await;
    assert!(!output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "ERROR backend%20error\n"
    );
}
