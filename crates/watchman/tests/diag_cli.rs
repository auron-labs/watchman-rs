/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(unix)]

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
    let server = spawn_server(&sock, &root, WatcherKind::PlatformNative, 10);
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
        stdout.contains("endpoint: unix socket (path withheld)"),
        "{stdout}"
    );
    assert!(!stdout.contains(&sock.display().to_string()), "{stdout}");
    assert!(!stdout.contains(&cli.display().to_string()), "{stdout}");
    assert!(
        stdout.contains(&format!("cli version: {}", env!("CARGO_PKG_VERSION"))),
        "{stdout}"
    );
    assert!(stdout.contains("## system"), "{stdout}");
    assert!(stdout.contains("platform: "), "{stdout}");
    assert!(
        stdout.contains(&format!("package version: {}", env!("CARGO_PKG_VERSION"))),
        "{stdout}"
    );
    assert!(stdout.contains("## watch-list"), "{stdout}");
    assert!(stdout.contains("## debug-status"), "{stdout}");
    assert!(stdout.contains("status: failed"), "{stdout}");
    assert!(
        stdout.contains("Watchman diagnostic probe failed with status Some(7)"),
        "{stdout}"
    );
    assert!(stdout.contains("## watch 1"), "{stdout}");
    assert!(!stdout.contains(&root.display().to_string()), "{stdout}");
    assert!(!stderr.contains(&root.display().to_string()), "{stderr}");
    assert!(stdout.contains("subscriptions: ok"), "{stdout}");
    assert!(stdout.contains("subscriptions count: 1"), "{stdout}");
    assert!(stdout.contains("asserted states: ok"), "{stdout}");
    assert!(stdout.contains("asserted states count: 1"), "{stdout}");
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
    let server = spawn_server(&sock, &root, WatcherKind::PlatformNative, 10);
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
        stdout.contains("endpoint: unix socket (path withheld)"),
        "{stdout}"
    );
    assert!(!stdout.contains(&sock.display().to_string()), "{stdout}");
    assert!(!stdout.contains(&cli.display().to_string()), "{stdout}");
    assert!(
        stdout.contains(&format!("cli version: {}", env!("CARGO_PKG_VERSION"))),
        "{stdout}"
    );
    assert!(stdout.contains("## system"), "{stdout}");
    assert!(stdout.contains("## debug-status"), "{stdout}");
    assert!(stdout.contains("status: ok"), "{stdout}");
    assert!(stdout.contains("status: ok from fake cli"), "{stdout}");
    assert!(stdout.contains("threads: 2"), "{stdout}");
    assert!(stdout.contains("## version"), "{stdout}");
    assert!(stdout.contains("version: 0.1.0"), "{stdout}");
    assert!(stdout.contains("subscriptions: ok"), "{stdout}");
    assert!(stdout.contains("subscriptions count: 1"), "{stdout}");
    assert!(stdout.contains("asserted states: ok"), "{stdout}");
    assert!(stdout.contains("asserted states count: 1"), "{stdout}");
    assert!(stdout.contains("content-hash cache stats: ok"), "{stdout}");
    assert!(
        stdout.contains("symlink-target cache stats: ok"),
        "{stdout}"
    );
    assert!(stdout.contains("## watch 1"), "{stdout}");
    assert!(!stdout.contains(&root.display().to_string()), "{stdout}");
    assert!(!stderr.contains(&root.display().to_string()), "{stderr}");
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
fn diag_binary_omits_sensitive_failed_probe_output() {
    let _guard = env_lock_guard();

    let root = temp_path("diag-cli-redacted-root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(root.join("hello.txt"), b"hello\n").unwrap();
    fs::write(root.join("missing.txt"), b"missing\n").unwrap();

    let sock = temp_path("diag-cli-redacted.sock");
    let _ = fs::remove_file(&sock);
    let server = spawn_server(&sock, &root, WatcherKind::PlatformNative, 10);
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
    let _token_guard = EnvVarGuard::set("WATCHMAN_AUTH_TOKEN", "diag-env-secret");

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
    assert!(stdout.contains("## debug-status"), "{stdout}");
    assert!(stdout.contains("status: failed"), "{stdout}");
    assert!(
        stdout.contains("Watchman diagnostic probe failed with status Some(7)"),
        "{stdout}"
    );
    assert!(!stdout.contains("abc123"), "{stdout}");
    assert!(!stdout.contains("top-secret"), "{stdout}");
    assert!(!stdout.contains("crumb"), "{stdout}");
    assert!(
        stdout.contains("WATCHMAN_AUTH_TOKEN (value withheld)"),
        "{stdout}"
    );
    assert!(!stdout.contains("diag-env-secret"), "{stdout}");
    assert!(!stdout.contains("/home/identifying-user"), "{stdout}");
    assert!(!stdout.contains("/srv/private"), "{stdout}");

    server.join().unwrap();
}

#[cfg(not(feature = "fb"))]
#[test]
fn rage_non_facebook_build_redirects_to_diag_without_collecting_local_data() {
    let _guard = env_lock_guard();
    let identifying_path = "/home/identifying-user/private-watchman-state";
    let output = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .args([
            "rage",
            "--socket",
            identifying_path,
            "--watchman-cli-path",
            "/srv/private/watchman",
        ])
        .env("WATCHMAN_SOCK", identifying_path)
        .env("WATCHMAN_SECRET", "rage-secret")
        .output()
        .unwrap();

    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let rendered = format!("{stdout}{stderr}");
    assert!(rendered.contains("watchman diag"), "{rendered}");
    assert!(!rendered.contains(identifying_path), "{rendered}");
    assert!(!rendered.contains("/srv/private/watchman"), "{rendered}");
    assert!(!rendered.contains("rage-secret"), "{rendered}");
    assert!(!rendered.contains("State information"), "{rendered}");
    assert!(!rendered.contains("Log samples"), "{rendered}");
}
