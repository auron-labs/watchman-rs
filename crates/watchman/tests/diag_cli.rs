/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

pub mod common;

use std::fs;
use std::process::Command;

use common::{
    DebugStatusBehavior, EnvVarGuard, WatcherKind, env_lock_guard, spawn_server, temp_path,
    wait_for_socket, write_fake_watchman_cli,
};

#[test]
fn diag_binary_uses_explicit_socket_override_and_reports_failed_probe_section() {
    let _guard = env_lock_guard();

    let root = temp_path("diag-cli-explicit-root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(root.join("hello.txt"), b"hello\n").unwrap();
    fs::write(root.join("missing.txt"), b"missing\n").unwrap();

    let sock = temp_path("diag-cli-explicit.sock");
    let _ = fs::remove_file(&sock);
    let server = spawn_server(&sock, &root, WatcherKind::Inotify, 10);
    wait_for_socket(&sock);

    let cli = temp_path("diag-cli-explicit-watchman");
    let args_log = temp_path("diag-cli-explicit.args");
    write_fake_watchman_cli(&cli, &sock, &args_log, DebugStatusBehavior::Fail);

    let _sock_guard = EnvVarGuard::unset("WATCHMAN_SOCK");

    let output = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .args([
            "diag",
            "--socket",
            sock.to_str().unwrap(),
            "--watchman-cli-path",
            cli.to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert!(output.status.success(), "{:?}", output);

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stdout.contains("watchman diag report"), "{stdout}");
    assert!(stdout.contains("## discovery"), "{stdout}");
    assert!(
        stdout.contains(&format!("resolved socket: {}", sock.display())),
        "{stdout}"
    );
    assert!(stdout.contains("cli version: 0.1.0"), "{stdout}");
    assert!(stdout.contains("## system"), "{stdout}");
    assert!(stdout.contains("platform: "), "{stdout}");
    assert!(stdout.contains("package version: 0.1.0"), "{stdout}");
    assert!(stdout.contains("## watch-list"), "{stdout}");
    assert!(stdout.contains("## debug-status"), "{stdout}");
    assert!(stdout.contains("status: failed"), "{stdout}");
    assert!(
        stdout.contains("stderr: debug-status probe failed"),
        "{stdout}"
    );
    assert!(stdout.contains("## watch: "), "{stdout}");
    assert!(stdout.contains("subscriptions: ok"), "{stdout}");
    assert!(stdout.contains("sub-main"), "{stdout}");
    assert!(stdout.contains("asserted states: ok"), "{stdout}");
    assert!(stdout.contains("busy"), "{stdout}");
    assert!(stdout.contains("content-hash cache stats: ok"), "{stdout}");
    assert!(
        stdout.contains("symlink-target cache stats: ok"),
        "{stdout}"
    );
    assert!(
        stdout.contains("mismatch summary: missing=1 phantom=0 mismatched=0"),
        "{stdout}"
    );
    assert!(stderr.contains("[watchman diag] discovery"), "{stderr}");
    assert!(stderr.contains("[watchman diag] system"), "{stderr}");
    assert!(stderr.contains("[watchman diag] watch-list"), "{stderr}");

    let logged_args = fs::read_to_string(&args_log).unwrap();
    assert_eq!(
        logged_args.lines().collect::<Vec<_>>(),
        vec!["--pretty debug-status"]
    );

    server.join().unwrap();
}

#[test]
fn diag_binary_discovers_socket_via_watchman_cli_fallback() {
    let _guard = env_lock_guard();

    let root = temp_path("diag-cli-discovery-root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(root.join("hello.txt"), b"hello\n").unwrap();
    fs::write(root.join("missing.txt"), b"missing\n").unwrap();

    let sock = temp_path("diag-cli-discovery.sock");
    let _ = fs::remove_file(&sock);
    let server = spawn_server(&sock, &root, WatcherKind::Inotify, 10);
    wait_for_socket(&sock);

    let cli = temp_path("diag-cli-discovery-watchman");
    let args_log = temp_path("diag-cli-discovery.args");
    write_fake_watchman_cli(&cli, &sock, &args_log, DebugStatusBehavior::Success);

    let _sock_guard = EnvVarGuard::unset("WATCHMAN_SOCK");

    let output = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .args(["diag", "--watchman-cli-path", cli.to_str().unwrap()])
        .output()
        .unwrap();

    assert!(output.status.success(), "{:?}", output);

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stdout.contains("watchman diag report"), "{stdout}");
    assert!(stdout.contains("## discovery"), "{stdout}");
    assert!(
        stdout.contains(&format!("resolved socket: {}", sock.display())),
        "{stdout}"
    );
    assert!(stdout.contains("cli version: 0.1.0"), "{stdout}");
    assert!(stdout.contains("## system"), "{stdout}");
    assert!(stdout.contains("## debug-status"), "{stdout}");
    assert!(stdout.contains("status: ok"), "{stdout}");
    assert!(stdout.contains("status: ok from fake cli"), "{stdout}");
    assert!(stdout.contains("threads: 2"), "{stdout}");
    assert!(stdout.contains("## version"), "{stdout}");
    assert!(stdout.contains("version: 0.1.0"), "{stdout}");
    assert!(stdout.contains("subscriptions: ok"), "{stdout}");
    assert!(stdout.contains("asserted states: ok"), "{stdout}");
    assert!(stdout.contains("content-hash cache stats: ok"), "{stdout}");
    assert!(
        stdout.contains("symlink-target cache stats: ok"),
        "{stdout}"
    );
    assert!(stderr.contains("[watchman diag] discovery"), "{stderr}");
    assert!(stderr.contains("[watchman diag] version"), "{stderr}");

    let logged_args = fs::read_to_string(&args_log).unwrap();
    assert_eq!(
        logged_args.lines().collect::<Vec<_>>(),
        vec![
            "--output-encoding bser-v2 get-sockname",
            "--pretty debug-status"
        ]
    );

    server.join().unwrap();
}

#[test]
fn diag_binary_redacts_sensitive_failed_probe_output() {
    let _guard = env_lock_guard();

    let root = temp_path("diag-cli-redacted-root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(root.join("hello.txt"), b"hello\n").unwrap();
    fs::write(root.join("missing.txt"), b"missing\n").unwrap();

    let sock = temp_path("diag-cli-redacted.sock");
    let _ = fs::remove_file(&sock);
    let server = spawn_server(&sock, &root, WatcherKind::Inotify, 10);
    wait_for_socket(&sock);

    let cli = temp_path("diag-cli-redacted-watchman");
    let args_log = temp_path("diag-cli-redacted.args");
    write_fake_watchman_cli(
        &cli,
        &sock,
        &args_log,
        DebugStatusBehavior::FailWithSensitiveOutput,
    );

    let _sock_guard = EnvVarGuard::unset("WATCHMAN_SOCK");

    let output = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .args([
            "diag",
            "--socket",
            sock.to_str().unwrap(),
            "--watchman-cli-path",
            cli.to_str().unwrap(),
        ])
        .output()
        .unwrap();

    assert!(output.status.success(), "{:?}", output);

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("stdout: token=<redacted>"), "{stdout}");
    assert!(stdout.contains("keep=visible"), "{stdout}");
    assert!(stdout.contains("credentials: <redacted>"), "{stdout}");
    assert!(
        stdout.contains(r#"stderr: {"cookie":"<redacted>","safe":"stderr ok"}"#),
        "{stdout}"
    );
    assert!(!stdout.contains("abc123"), "{stdout}");
    assert!(!stdout.contains("top-secret"), "{stdout}");
    assert!(!stdout.contains("crumb"), "{stdout}");

    server.join().unwrap();
}
