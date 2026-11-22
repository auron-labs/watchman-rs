/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(test)]
#[cfg(unix)]
use nix::unistd::Uid;
#[cfg(unix)]
use serde::Deserialize;
#[cfg(unix)]
use serde_json::json;
#[cfg(unix)]
use std::collections::BTreeSet;
#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::net::UnixListener;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(unix)]
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Stdio;
#[cfg(unix)]
use std::time::Duration;

mod common;
#[cfg(unix)]
mod independent_bser;

#[cfg(unix)]
use common::{
    Daemon, EnvVarGuard, ForegroundDaemon, RunningDaemon, connect_unix_stream,
    isolated_runtime_env, runtime_dir, send_shutdown_server, socket_args, temp_root,
    wait_for_absence, wait_for_path, wait_until, wait_until_for,
};
use common::{process_state, watchman_command};
#[cfg(unix)]
use independent_bser::{
    IndependentBserString, IndependentBserStringKind, IndependentBserValue,
    assert_v2_header_and_string_contract, decode_independent_bser_frame, decode_v2_frame,
    expected_error_string_kind, expected_normal_string_kind,
};

#[cfg(unix)]
use watchman::args::Args;
#[cfg(unix)]
use watchman::daemon::{run_foreground, spawn_background};
#[cfg(unix)]
use watchman::pdu::SubscribeRequest;
#[cfg(unix)]
use watchman::process_lock::{ProcessLock, read_pidfile};
#[cfg(unix)]
use watchman::signals;
#[cfg(unix)]
use watchman::socket_perms::ensure_runtime_directory;
#[cfg(unix)]
use watchman::{CanonicalPath, Connector, SubscriptionData};

#[cfg(any(unix, windows))]
#[test]
fn binary_help_advertises_client_request_interface() {
    let output = watchman_command()
        .arg("--help")
        .output()
        .expect("watchman help should run");
    assert!(output.status.success(), "help failed: {output:?}");
    let help = String::from_utf8(output.stdout).unwrap();
    for option in [
        "-j, --json-command",
        "-p, --persistent",
        "--server-encoding",
        "--output-encoding",
        "--no-spawn",
        "--no-local",
        "--no-pretty",
    ] {
        assert!(help.contains(option), "help omitted {option}: {help}");
    }
    assert_eq!(output.stderr, [] as [u8; 0]);
}

#[cfg(unix)]
use watchman::prelude::*;

#[cfg(unix)]
query_result_type! {
    struct NameAndExists {
        name: NameField,
        exists: ExistsField,
    }
}

#[cfg(unix)]
#[derive(Deserialize, Debug, Clone)]
struct InvalidSubscriptionFields;

#[cfg(unix)]
impl QueryFieldList for InvalidSubscriptionFields {
    fn field_list() -> Vec<&'static str> {
        vec!["unsupported"]
    }
}

#[cfg(unix)]
#[test]
fn second_lock_attempt_fails() {
    let (_dir, root) = temp_root();
    let path = root.join("lock");
    let _first = ProcessLock::try_acquire(&path).expect("first lock should succeed");
    let second = ProcessLock::try_acquire(&path);
    assert!(second.is_err(), "second lock attempt should fail");
}

#[cfg(unix)]
#[test]
fn pidfile_contains_active_pid() {
    let (_dir, root) = temp_root();
    let path = root.join("pid");
    let lock = ProcessLock::try_acquire(&path).expect("lock should succeed");
    lock.write_pid().expect("pid write should succeed");
    let pid = read_pidfile(&path).expect("pidfile should be readable");
    assert_eq!(pid.trim(), std::process::id().to_string());
}

#[cfg(unix)]
#[test]
fn foreground_mode_writes_pid() {
    let _state = process_state();
    let daemon = Daemon::new();
    let _bind_exit = EnvVarGuard::set("WATCHMAN_RUST_EXIT_AFTER_BIND", "1");

    run_foreground(socket_args(daemon.socket.clone(), daemon.pidfile.clone()))
        .expect("foreground run should initialize and write pid");

    let pid = read_pidfile(&daemon.pidfile).expect("pidfile should be readable");
    assert_eq!(pid.trim(), std::process::id().to_string());
}

#[cfg(unix)]
#[test]
fn foreground_startup_continues_after_corrupt_statefile() {
    let _state = process_state();
    let daemon = Daemon::new();
    std::fs::write(&daemon.statefile, b"{not-json\n").unwrap();
    let _bind_exit = EnvVarGuard::set("WATCHMAN_RUST_EXIT_AFTER_BIND", "1");

    let mut args = socket_args(daemon.socket.clone(), daemon.pidfile.clone());
    args.statefile = Some(daemon.statefile.clone());
    run_foreground(args).expect("corrupt optional state should not prevent startup");

    assert!(daemon.socket.exists(), "startup should bind before exiting");
}

/// Writes an empty global config so the startup failure under test comes from
/// the socket directory, not from whatever config the host has.
#[cfg(unix)]
fn empty_global_config(dir: &Path) -> EnvVarGuard {
    let config = dir.join("global-config.json");
    std::fs::write(&config, b"{}\n").unwrap();
    EnvVarGuard::set("WATCHMAN_CONFIG_FILE", config)
}

#[cfg(unix)]
fn startup_error(args: Args) -> String {
    format!(
        "{:#}",
        run_foreground(args).expect_err("startup should be rejected")
    )
}

#[cfg(unix)]
#[test]
fn foreground_startup_rejects_socket_directory_not_owned_by_user() {
    let _state = process_state();
    let daemon = Daemon::new();
    let _config = empty_global_config(&daemon.dir);

    // The check refuses before anything is created. Root owns every directory
    // it creates itself, so hand a directory to another uid in that case.
    let foreign_dir = if Uid::effective().is_root() {
        let foreign = daemon.dir.join("foreign");
        std::fs::create_dir(&foreign).unwrap();
        nix::unistd::chown(&foreign, Some(Uid::from_raw(65534)), None).unwrap();
        foreign
    } else {
        PathBuf::from("/")
    };
    let socket = foreign_dir.join("watchman-foreign-dir.sock");

    let message = startup_error(socket_args(socket, daemon.pidfile.clone()));
    assert!(
        message.contains(&format!(
            "refusing to use socket directory {}",
            foreign_dir.display()
        )) && message.contains("doesn't match your euid"),
        "unexpected error: {message}"
    );
}

#[cfg(unix)]
#[test]
fn foreground_startup_rejects_group_or_world_writable_socket_directory() {
    let _state = process_state();
    let daemon = Daemon::new();
    let _config = empty_global_config(&daemon.dir);
    let writable = daemon.dir.join("writable");
    std::fs::create_dir(&writable).unwrap();
    std::fs::set_permissions(&writable, std::fs::Permissions::from_mode(0o777)).unwrap();

    let message = startup_error(socket_args(
        writable.join("watchman.sock"),
        daemon.pidfile.clone(),
    ));
    assert!(message.contains("refusing to use socket directory"));
    assert!(
        message.contains("allow group or others to write to it"),
        "unexpected error: {message}"
    );
}

#[cfg(unix)]
#[test]
fn foreground_startup_accepts_symlinked_watchman_runtime_directory() {
    let _state = process_state();
    let daemon = Daemon::new();
    let (_tmp, root) = temp_root();
    let symlink_dir = root.join("link");
    std::os::unix::fs::symlink(&daemon.dir, &symlink_dir).unwrap();
    let socket = symlink_dir.join("watchman.sock");
    let _bind_exit = EnvVarGuard::set("WATCHMAN_RUST_EXIT_AFTER_BIND", "1");

    run_foreground(socket_args(socket.clone(), daemon.pidfile.clone()))
        .expect("startup should follow symlinked watchman-managed runtime directories safely");

    assert_eq!(
        std::fs::metadata(&daemon.dir).unwrap().mode() & 0o7777,
        0o2700
    );
    assert_eq!(std::fs::metadata(&socket).unwrap().mode() & 0o777, 0o600);
}

#[cfg(unix)]
#[test]
fn discovery_reader_rejects_symlinked_discovery_file() {
    let _state = process_state();
    let daemon = Daemon::new();
    let _env = isolated_runtime_env(&daemon.dir);
    ensure_runtime_directory(&daemon.dir.join("watchman"), Uid::effective()).unwrap();

    let discovery_path = watchman::daemon::discovery_file_path();
    let target = daemon.dir.join("discovery-target");
    std::fs::write(&target, b"/tmp/not-used.sock\n").unwrap();
    std::os::unix::fs::symlink(&target, &discovery_path).unwrap();

    let err = watchman::daemon::read_discovery_socket_path()
        .expect_err("discovery reads should reject symlinked files");
    let message = format!("{err:#}");
    assert!(
        message.contains("opening discovery file")
            || message.contains("Too many levels of symbolic links"),
        "unexpected error: {message}"
    );
}

#[cfg(unix)]
#[test]
fn foreground_startup_rejects_existing_unmanaged_socket_directory() {
    let _state = process_state();
    let (_tmp, root) = temp_root();
    let unmanaged = root.join("unmanaged");
    std::fs::create_dir(&unmanaged).unwrap();
    std::fs::set_permissions(&unmanaged, std::fs::Permissions::from_mode(0o700)).unwrap();

    let message = startup_error(socket_args(
        unmanaged.join("watchman.sock"),
        root.join("pid"),
    ));
    assert!(message.contains("refusing to use socket directory"));
    assert!(message.contains("not a watchman-managed runtime directory"));
}

#[cfg(unix)]
#[test]
fn default_startup_rejects_group_or_world_writable_runtime_directory() {
    let _state = process_state();
    let (_tmp, root) = temp_root();
    let runtime_base = root.join("base");
    std::fs::create_dir(&runtime_base).unwrap();
    let watchman_dir = runtime_base.join("watchman");
    ensure_runtime_directory(&watchman_dir, Uid::effective()).unwrap();
    std::fs::set_permissions(&watchman_dir, std::fs::Permissions::from_mode(0o777)).unwrap();
    let _env = isolated_runtime_env(&runtime_base);
    let _config = empty_global_config(&root);

    let message = startup_error(socket_args(
        watchman::daemon::default_socket_path(),
        root.join("pid"),
    ));
    assert!(message.contains("refusing to use socket directory"));
    assert!(message.contains("allow group or others to write to it"));
}

#[cfg(unix)]
#[test]
fn explicit_startup_rejects_an_insecure_existing_socket() {
    let _state = process_state();
    let daemon = Daemon::new();
    let _config = empty_global_config(&daemon.dir);
    let listener = UnixListener::bind(&daemon.socket).unwrap();
    std::fs::set_permissions(&daemon.socket, std::fs::Permissions::from_mode(0o666)).unwrap();
    drop(listener);

    let message = startup_error(socket_args(daemon.socket.clone(), daemon.pidfile.clone()));
    assert!(message.contains("refusing to replace insecure socket"));
    assert!(message.contains("allow group or others to write to it"));
    assert!(
        daemon.socket.exists(),
        "rejected sockets must not be removed"
    );
}

#[cfg(unix)]
#[test]
fn inherited_startup_rejects_insecure_socket_and_directory() {
    let _state = process_state();
    let daemon = Daemon::new();
    let config = daemon.dir.join("global-config.json");
    std::fs::write(&config, b"{}\n").unwrap();

    let output = run_inetd_startup(&daemon.socket, &config, 0o666);
    assert!(
        !output.status.success(),
        "insecure inherited socket must fail"
    );
    let message = String::from_utf8_lossy(&output.stderr);
    assert!(
        message.contains("refusing to use inherited listener"),
        "{message}"
    );
    assert!(
        message.contains("allow group or others to write to it"),
        "{message}"
    );
    let _ = std::fs::remove_file(&daemon.socket);

    std::fs::set_permissions(&daemon.dir, std::fs::Permissions::from_mode(0o777)).unwrap();
    let output = run_inetd_startup(&daemon.socket, &config, 0o600);
    assert!(
        !output.status.success(),
        "insecure inherited directory must fail"
    );
    let message = String::from_utf8_lossy(&output.stderr);
    assert!(
        message.contains("refusing to use socket directory"),
        "{message}"
    );
    assert!(
        message.contains("allow group or others to write to it"),
        "{message}"
    );
}

#[cfg(unix)]
#[test]
fn inherited_startup_rejects_socket_path_mismatch() {
    let _state = process_state();
    let daemon = Daemon::new();
    let config = daemon.dir.join("global-config.json");
    std::fs::write(&config, b"{}\n").unwrap();
    let bound_socket = daemon.dir.join("socket-a");
    let configured_socket = daemon.dir.join("socket-b");

    let output = run_inetd_startup_with_path(&bound_socket, &configured_socket, &config, 0o600);
    assert!(!output.status.success(), "mismatched socket path must fail");
    let message = String::from_utf8_lossy(&output.stderr);
    assert!(
        message.contains("does not match inherited listener path"),
        "{message}"
    );
    assert!(
        message.contains(&configured_socket.display().to_string()),
        "{message}"
    );
    assert!(
        message.contains(&bound_socket.display().to_string()),
        "{message}"
    );
}

#[cfg(unix)]
#[test]
fn startup_rejects_non_owner_socket_access_configuration() {
    let _state = process_state();
    let daemon = Daemon::new();

    let cases: [(&[u8], &str); 4] = [
        (
            b"{\"sock_access\":{\"group\":true}}\n",
            "sock_access.group requests group access",
        ),
        (
            b"{\"sock_access\":{\"others\":true}}\n",
            "sock_access.others requests other access",
        ),
        (
            b"{\"sock_group\":\"wheel\"}\n",
            "sock_group requests group access",
        ),
        (
            b"{\"secondary_sock_group\":\"wheel\"}\n",
            "secondary_sock_group requests secondary-group access",
        ),
    ];
    for (index, (contents, expected)) in cases.into_iter().enumerate() {
        let config = daemon.dir.join(format!("access-config-{index}.json"));
        std::fs::write(&config, contents).unwrap();
        let _config_guard = EnvVarGuard::set("WATCHMAN_CONFIG_FILE", &config);

        let message = startup_error(socket_args(
            daemon.dir.join("insecure-config.sock"),
            daemon.pidfile.clone(),
        ));
        assert!(message.contains(expected), "unexpected error: {message}");
    }
}

#[cfg(unix)]
#[test]
fn foreground_startup_does_not_autowire_cpp_delegate() {
    let _state = process_state();
    let daemon = Daemon::new();
    let delegate_socket = daemon.dir.join("watchman.sock.cpp");
    let _bind_exit = EnvVarGuard::set("WATCHMAN_RUST_EXIT_AFTER_BIND", "1");

    run_foreground(socket_args(daemon.socket.clone(), daemon.pidfile.clone()))
        .expect("foreground run should initialize without delegate sidecar");

    assert!(
        !delegate_socket.exists(),
        "daemon startup should not create a delegated C++ socket"
    );
}

#[cfg(unix)]
#[test]
fn background_spawn_refuses_second_instance() {
    let (_tmp, root) = temp_root();
    let pidfile = root.join("background.pid");
    let _first = ProcessLock::try_acquire(&pidfile).expect("first lock should succeed");
    let args = Args {
        foreground: false,
        ..socket_args(root.join("background.sock"), pidfile)
    };
    let second = spawn_background(args);
    assert!(
        second.is_err(),
        "background spawn should fail when pidfile already locked"
    );
}

#[cfg(unix)]
#[test]
fn binary_inetd_mode_adopts_inherited_listener_and_keeps_socket_path() {
    let _state = process_state();
    let daemon = Daemon::new();
    let _env = isolated_runtime_env(&daemon.dir);
    let socket = daemon.dir.join("inetd.sock");
    let discovery = watchman::daemon::discovery_file_path();

    let listener = UnixListener::bind(&socket).expect("inetd listener should bind");
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))
        .expect("inetd listener should be owner-only");
    #[cfg(not(target_os = "macos"))]
    assert_eq!(
        unsafe { libc::fchmod(listener.as_raw_fd(), 0o600) },
        0,
        "inetd listener descriptor should be owner-only"
    );
    let stdin_fd = unsafe { libc::dup(listener.as_raw_fd()) };
    assert!(stdin_fd >= 0, "dup should succeed for inetd listener");
    let stdin_file = unsafe { std::fs::File::from_raw_fd(stdin_fd) };

    let mut child = watchman_command()
        .args(["--foreground", "--inetd", "--unix-listener-path"])
        .arg(&socket)
        .arg("--pidfile")
        .arg(&daemon.pidfile)
        .arg("--logfile")
        .arg(&daemon.logfile)
        .arg("--statefile")
        .arg(&daemon.statefile)
        .stdin(Stdio::from(stdin_file))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("watchman inetd daemon should launch");

    wait_for_path(&daemon.pidfile);
    wait_for_path(&discovery);

    let sockname = send_json_request(&socket, &json!(["get-sockname"]));
    assert_eq!(sockname["sockname"], json!(socket.display().to_string()));

    send_shutdown_server(&socket);
    let status = child.wait().expect("inetd daemon should exit");
    assert!(status.success(), "inetd daemon should exit cleanly");

    assert!(
        socket.exists(),
        "inetd mode should not unlink the supervisor-owned socket path"
    );
    wait_for_absence(&discovery);
    wait_for_absence(&daemon.pidfile);
    drop(listener);
}

#[cfg(unix)]
#[test]
fn binary_can_daemonize_and_accept_requests() {
    let _state = process_state();
    let daemon = Daemon::new();
    let running = daemon.start();

    let pid = read_pidfile(&daemon.pidfile).expect("daemon pidfile should be readable");
    assert!(
        pid.trim().parse::<u32>().is_ok(),
        "daemon pidfile should contain a numeric pid"
    );

    let response = send_json_request(&daemon.socket, &json!(["get-sockname"]));
    assert_eq!(
        response["sockname"],
        json!(daemon.socket.display().to_string())
    );

    running.shutdown();
}

#[cfg(unix)]
#[test]
fn background_binary_writes_default_log_next_to_selected_statefile() {
    let _state = process_state();
    let mut daemon = Daemon::new();
    daemon.statefile = daemon.dir.join("selected-state.json");
    let logfile = daemon.statefile.with_extension("log");
    let root = daemon.watch_root();
    let running = daemon.start_with(&[daemon.statefile_arg()]);

    wait_for_path(&logfile);
    let watched = send_json_request(&daemon.socket, &json!(["watch", root.clone()]));
    assert_eq!(watched["watch"], json!(root));
    let contents = wait_for_log_entry(&logfile, "crawl");
    assert!(
        contents.contains(&root.display().to_string()),
        "crawl log omitted root {}: {contents}",
        root.display()
    );
    let recrawl = send_json_request(&daemon.socket, &json!(["debug-recrawl", root]));
    assert_eq!(recrawl["recrawl"], json!(true));
    let contents = wait_for_log_entry(&logfile, "recrawl started");
    assert!(
        contents.contains("debug-recrawl"),
        "recrawl log omitted its reason: {contents}"
    );
    wait_for_log_entry(&logfile, "client disconnected: peer closed the connection");

    running.shutdown();
}

#[cfg(unix)]
#[test]
fn background_log_does_not_alias_log_suffix_statefile() {
    let _state = process_state();
    let mut daemon = Daemon::new();
    daemon.statefile = daemon.dir.join("selected-state.log");
    let logfile = daemon.dir.join("selected-state.log.log");
    let root = daemon.watch_root();

    let running = daemon.start_with(&[daemon.statefile_arg()]);
    let watched = send_json_request(&daemon.socket, &json!(["watch", root.clone()]));
    assert_eq!(watched["watch"], json!(root));
    running.shutdown();

    let saved_state: serde_json::Value = serde_json::from_slice(
        &std::fs::read(&daemon.statefile).expect("watch should persist selected statefile"),
    )
    .expect("default logging must not corrupt the selected statefile");
    assert!(saved_state.is_object());
    wait_for_path(&logfile);

    let running = daemon.start_with(&[daemon.statefile_arg()]);
    let watches = send_json_request(&daemon.socket, &json!(["watch-list"]));
    assert_eq!(watches["roots"], json!([root]));
    running.shutdown();
}

/// Without a saved state the default log still lands next to the listener, and
/// a listener whose name already ends in `.log` gets a distinct log file.
#[cfg(unix)]
#[test]
fn background_no_save_state_writes_log_next_to_listener() {
    let _state = process_state();
    for (socket_name, log_name) in [
        ("watchman.sock", "watchman.log"),
        ("watchman.listener.log", "watchman.listener.log.log"),
    ] {
        let mut daemon = Daemon::new();
        daemon.socket = daemon.dir.join(socket_name);
        let running = daemon.start_with(&["--no-save-state".to_string()]);

        wait_for_path(&daemon.dir.join(log_name));
        let states: Vec<_> = std::fs::read_dir(&daemon.dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "state"))
            .collect();
        assert!(
            states.is_empty(),
            "--no-save-state must not create a statefile: {states:?}"
        );

        running.shutdown();
    }
}

#[cfg(unix)]
#[test]
fn background_debug_status_reports_live_health_and_connection_counts() {
    let _state = process_state();
    let daemon = Daemon::new();
    let root = daemon.watch_root();
    // A large tree keeps the initial crawl running long enough to observe.
    for index in 0..20_000 {
        std::fs::write(root.join(format!("file-{index}")), b"x").unwrap();
    }
    let running = daemon.start();
    let socket = daemon.socket.as_path();

    let mut idle_diagnostic = connect_unix_stream(socket);
    idle_diagnostic
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    wait_for_status(socket, "the idle connection to be counted", |status| {
        status["connections"].as_u64().unwrap_or_default() >= 2
    });

    let watch_socket = socket.to_path_buf();
    let watch_root = root.clone();
    let (watch_started, watch_started_rx) = std::sync::mpsc::channel();
    let watch = std::thread::spawn(move || {
        let mut stream = connect_unix_stream(&watch_socket);
        write_json_stream_request(&mut stream, &json!(["watch-project", watch_root]));
        watch_started.send(()).unwrap();
        read_json_stream_response(&mut stream)
    });
    watch_started_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("watch-project request should be sent");

    let during_crawl = wait_for_status(socket, "the initial crawl", |status| {
        status["roots"][0]["crawl_status"] == "crawling"
    });
    let mut sampled_lock_hold_ms = current_lock_hold_ms(&during_crawl);
    write_json_stream_request(&mut idle_diagnostic, &json!(["debug-status"]));
    let reused_idle_status =
        read_json_stream_response_timeout(&mut idle_diagnostic, Duration::from_secs(2));
    assert_eq!(
        reused_idle_status["roots"][0]["crawl_status"],
        json!("crawling"),
        "an idle diagnostic connection must read status during a crawl"
    );

    let event_root = root.clone();
    let event_writer = std::thread::spawn(move || {
        for index in 0..5_000 {
            std::fs::write(event_root.join(format!("queued-event-{index}")), b"x")
                .expect("write watcher event");
        }
    });
    let slow_hold_deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut observed_watcher_backlog = false;
    while std::time::Instant::now() < slow_hold_deadline {
        write_json_stream_request(&mut idle_diagnostic, &json!(["debug-status"]));
        let status =
            read_json_stream_response_timeout(&mut idle_diagnostic, Duration::from_secs(2));
        let root_status = &status["roots"][0];
        if root_status["crawl_status"] != json!("crawling") {
            break;
        }
        sampled_lock_hold_ms = sampled_lock_hold_ms.max(current_lock_hold_ms(&status));
        observed_watcher_backlog |= root_status["pending_watcher_events"]
            .as_u64()
            .is_some_and(|count| count > 0);
        if observed_watcher_backlog && sampled_lock_hold_ms >= 100.0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    event_writer
        .join()
        .expect("watcher event writer should finish");
    assert!(
        observed_watcher_backlog,
        "real watcher queue backlog was not visible during the crawl"
    );
    let root_status = &during_crawl["roots"][0];
    assert_eq!(root_status["done_initial"], json!(false));
    assert_eq!(root_status["health"], json!("starting"));
    assert!(during_crawl["connections"].as_u64().unwrap() >= 2);
    if cfg!(target_os = "linux") {
        assert!(during_crawl["threads"].as_u64().unwrap() >= 2);
        assert_eq!(during_crawl["thread_count_source"], json!("procfs"));
    } else {
        assert!(during_crawl["threads"].is_null());
        assert_eq!(during_crawl["thread_count_source"], json!("unavailable"));
    }
    assert!(sampled_lock_hold_ms > 0.0);

    let watched = watch.join().expect("watch-project client should finish");
    assert_eq!(watched["watch"], json!(root));
    let ready = send_json_request_timeout(socket, &json!(["debug-status"]), Duration::from_secs(2));
    assert_eq!(ready["roots"][0]["crawl_status"], json!("idle"));
    assert_eq!(ready["roots"][0]["done_initial"], json!(true));
    assert_eq!(ready["roots"][0]["health"], json!("healthy"));
    wait_for_status(socket, "the watcher backlog to drain", |status| {
        status["roots"][0]["pending_watcher_events"] == json!(0)
    });
    drop(idle_diagnostic);

    let recrawl_socket = socket.to_path_buf();
    let recrawl_root = root.clone();
    let (recrawl_started, recrawl_started_rx) = std::sync::mpsc::channel();
    let recrawl = std::thread::spawn(move || {
        let mut stream = connect_unix_stream(&recrawl_socket);
        write_json_stream_request(&mut stream, &json!(["debug-recrawl", recrawl_root]));
        recrawl_started.send(()).unwrap();
        read_json_stream_response(&mut stream)
    });
    recrawl_started_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("debug-recrawl request should be sent");
    let recrawling = wait_for_status(socket, "the recrawl", |status| {
        status["roots"][0]["crawl_status"] == "recrawling"
    });
    assert_eq!(recrawling["roots"][0]["done_initial"], json!(true));
    assert_eq!(recrawling["roots"][0]["health"], json!("degraded"));
    assert_eq!(
        recrawl.join().expect("debug-recrawl client should finish")["recrawl"],
        json!(true)
    );

    let idle_connection = connect_unix_stream(socket);
    wait_for_status(socket, "the idle client to be counted", |status| {
        status["connections"].as_u64().unwrap_or_default() >= 2
    });
    drop(idle_connection);
    wait_for_status(socket, "the closed client to be forgotten", |status| {
        status["connections"] == json!(1)
    });

    if sampled_lock_hold_ms >= 100.0 {
        wait_for_log_entry(&daemon.logfile, "slow global protocol-state lock hold");
    }
    running.shutdown();
}

#[cfg(unix)]
fn current_lock_hold_ms(status: &serde_json::Value) -> f64 {
    status["current_global_lock_hold_ms"]
        .as_f64()
        .expect("status should report a numeric current lock hold")
}

/// Polls `debug-status` until `condition` holds and returns that status.
#[cfg(unix)]
fn wait_for_status(
    socket: &Path,
    what: &str,
    condition: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    let mut matched = None;
    wait_until_for(what, Duration::from_secs(15), || {
        let status =
            send_json_request_timeout(socket, &json!(["debug-status"]), Duration::from_secs(2));
        let ok = condition(&status);
        if ok {
            matched = Some(status);
        }
        ok
    });
    matched.expect("condition matched")
}

#[cfg(unix)]
#[test]
fn background_binary_preserves_explicit_logfile_and_off_level() {
    let _state = process_state();
    let mut daemon = Daemon::new();
    daemon.statefile = daemon.dir.join("selected-state.json");
    let default_logfile = daemon.statefile.with_extension("log");
    daemon.logfile = daemon.dir.join("operator.log");
    let root = daemon.watch_root();
    let running = daemon.start_with(&[
        daemon.statefile_arg(),
        daemon.logfile_arg(),
        "--log-level=0".to_string(),
    ]);

    wait_for_path(&daemon.logfile);
    let watched = send_json_request(&daemon.socket, &json!(["watch", root]));
    assert!(watched.get("error").is_none(), "watch failed: {watched}");

    let contents = std::fs::read_to_string(&daemon.logfile).unwrap();
    assert!(
        contents.is_empty(),
        "off level should suppress logs: {contents}"
    );
    assert!(
        !default_logfile.exists(),
        "explicit --logfile must suppress the derived default log"
    );

    running.shutdown();
}

#[cfg(unix)]
#[test]
fn binary_restart_makes_saved_clock_fresh() {
    let _state = process_state();
    let daemon = Daemon::new();
    let root = daemon.dir.join("restart-root");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("before.txt"), b"before").unwrap();

    let running = daemon.start();
    let watched = send_json_request(&daemon.socket, &json!(["watch", root.clone()]));
    assert_eq!(watched["watch"], json!(root));
    let initial = send_json_request(
        &daemon.socket,
        &json!(["query", root.clone(), {"fields": ["name"]}]),
    );
    let old_clock = initial["clock"].as_str().unwrap().to_string();
    assert_eq!(initial["files"], json!(["before.txt"]));
    running.shutdown();

    let running = daemon.start();
    let recovered = send_json_request(
        &daemon.socket,
        &json!(["query", root.clone(), {"fields": ["name"], "since": old_clock}]),
    );
    assert_eq!(recovered["is_fresh_instance"], json!(true));
    assert_eq!(recovered["files"], json!(["before.txt"]));
    running.shutdown();
}

#[cfg(unix)]
#[test]
fn binary_restart_restores_default_statefile_watches_and_triggers() {
    let _state = process_state();
    let daemon = Daemon::new();
    let statefile = daemon.dir.join("watchman.sock.state");
    let watch_root = daemon.dir.join("watched-root");
    std::fs::create_dir(&watch_root).unwrap();
    let start = || daemon.start_with(&[daemon.logfile_arg()]);

    let running = start();
    let watched = send_json_request(&daemon.socket, &json!(["watch", watch_root]));
    assert_eq!(watched["watch"], json!(watch_root));
    let trigger = send_json_request(
        &daemon.socket,
        &json!([
            "trigger",
            watch_root,
            {"name": "restart-persisted", "command": ["echo", "ok"]}
        ]),
    );
    assert_eq!(trigger["triggerid"], json!("restart-persisted"));
    assert!(
        statefile.exists(),
        "custom listener should use its listener-derived default statefile"
    );
    running.shutdown();

    let running = start();
    let watches = send_json_request(&daemon.socket, &json!(["watch-list"]));
    assert_eq!(watches["roots"], json!([watch_root]));
    let triggers = send_json_request(&daemon.socket, &json!(["trigger-list", watch_root]));
    assert_eq!(triggers["triggers"][0]["name"], json!("restart-persisted"));
    assert_eq!(triggers["triggers"][0]["command"], json!(["echo", "ok"]));
    running.shutdown();
}

#[cfg(unix)]
#[test]
fn binary_startup_log_level_controls_initial_logging_threshold() {
    let _state = process_state();
    let daemon = Daemon::new();
    let running = daemon.start_with(&[
        daemon.logfile_arg(),
        daemon.statefile_arg(),
        "--log-level=0".to_string(),
    ]);

    let logged = send_json_request(
        &daemon.socket,
        &json!(["log", "debug", "suppressed at startup"]),
    );
    assert_eq!(logged["logged"], json!(true));
    let contents = std::fs::read_to_string(&daemon.logfile).unwrap_or_default();
    assert!(!contents.contains("suppressed at startup"));

    let set_level = send_json_request(&daemon.socket, &json!(["log-level", "debug"]));
    assert_eq!(set_level["log_level"], json!("debug"));

    let logged = send_json_request(
        &daemon.socket,
        &json!(["log", "debug", "enabled after update"]),
    );
    assert_eq!(logged["logged"], json!(true));
    let contents = std::fs::read_to_string(&daemon.logfile).unwrap_or_default();
    assert!(contents.contains("enabled after update"));

    running.shutdown();
}

#[cfg(unix)]
#[test]
fn binary_no_save_state_skips_persisting_watch_and_trigger_state() {
    let _state = process_state();
    let daemon = Daemon::new();
    let watch_root = daemon.dir.join("watched-root");
    std::fs::create_dir(&watch_root).unwrap();
    let running = daemon.start_with(&[
        daemon.logfile_arg(),
        daemon.statefile_arg(),
        "--no-save-state".to_string(),
    ]);

    let watched = send_json_request(&daemon.socket, &json!(["watch", watch_root.clone()]));
    assert_eq!(watched["watch"], json!(watch_root));
    let trigger = send_json_request(
        &daemon.socket,
        &json!([
            "trigger",
            watch_root,
            {"name": "persisted", "command": ["echo", "ok"]}
        ]),
    );
    assert_eq!(trigger["triggerid"], json!("persisted"));

    running.shutdown();
    assert!(
        !daemon.statefile.exists(),
        "--no-save-state daemon should not leave a statefile behind"
    );
}

#[cfg(unix)]
#[test]
fn binary_legacy_trigger_invocation_preserves_end_of_options_separator() {
    let _state = process_state();
    let daemon = Daemon::new();
    let watch_root = daemon.dir.join("watched-root");
    std::fs::create_dir(&watch_root).unwrap();
    let running = daemon.start_with(&[]);
    let root = watch_root.to_str().unwrap();
    let cli = |args: &[&str]| {
        let output = watchman_command()
            .arg("--sockname")
            .arg(&daemon.socket)
            .args(args)
            .output()
            .expect("watchman CLI request should run");
        assert!(output.status.success(), "CLI request failed: {output:?}");
        output.stdout
    };

    cli(&["watch", root]);
    cli(&["trigger", root, "legacy", "*.rs", "--", "echo", "ok"]);
    let listed: serde_json::Value = serde_json::from_slice(&cli(&["trigger-list", root])).unwrap();
    assert_eq!(listed["triggers"][0]["name"], "legacy");
    assert_eq!(listed["triggers"][0]["command"], json!(["echo", "ok"]));

    running.shutdown();
}

/// A bind failure that holds for every user: the socket's parent is a file.
#[cfg(unix)]
#[test]
fn binary_background_startup_reports_bind_failures() {
    let (_tmp, root) = temp_root();
    let not_a_directory = root.join("file");
    std::fs::write(&not_a_directory, b"x").unwrap();

    let status = watchman_command()
        .arg(format!(
            "--unix-listener-path={}",
            not_a_directory.join("watchman.sock").display()
        ))
        .status()
        .expect("watchman binary should launch");
    assert!(
        !status.success(),
        "daemon launcher should fail when the socket cannot be bound"
    );
}

/// Upstream spellings of the daemon startup flags that the Rust binary accepts.
#[cfg(unix)]
#[test]
fn binary_accepts_upstream_daemon_flag_spellings_for_startup() {
    type StartupArgs = fn(&Daemon) -> Vec<std::ffi::OsString>;
    let _state = process_state();
    let spellings: [(&str, StartupArgs); 4] = [
        ("-S", |d| {
            vec![
                "--foreground".into(),
                "-S".into(),
                "--unix-listener-path".into(),
                d.socket.clone().into(),
                "--pidfile".into(),
                d.pidfile.clone().into(),
            ]
        }),
        ("--sockname", |d| {
            vec![
                "--foreground".into(),
                "--sockname".into(),
                d.socket.clone().into(),
                "--pidfile".into(),
                d.pidfile.clone().into(),
            ]
        }),
        ("-f -u -o", |d| {
            vec![
                "-f".into(),
                "-u".into(),
                d.socket.clone().into(),
                "-o".into(),
                d.logfile.clone().into(),
                "--pidfile".into(),
                d.pidfile.clone().into(),
            ]
        }),
        ("--named-pipe-path", |d| {
            vec![
                "--foreground".into(),
                "--unix-listener-path".into(),
                d.socket.clone().into(),
                "--named-pipe-path".into(),
                "\\\\.\\pipe\\watchman-test".into(),
                "--pidfile".into(),
                d.pidfile.clone().into(),
            ]
        }),
    ];
    for (name, args) in spellings {
        let daemon = Daemon::new();
        let _env = isolated_runtime_env(&daemon.dir);
        let status = watchman_command()
            .args(args(&daemon))
            .arg("--no-save-state")
            .env("WATCHMAN_RUST_EXIT_AFTER_BIND", "1")
            .status()
            .expect("watchman binary should launch");
        assert!(status.success(), "{name}: daemon should accept the flags");
        assert!(daemon.socket.exists(), "{name}: socket should be bound");
        assert!(daemon.pidfile.exists(), "{name}: pidfile should be written");
    }
}

#[cfg(unix)]
#[test]
fn binary_version_flags_print_bare_package_version() {
    let expected = format!("{}\n", env!("CARGO_PKG_VERSION"));

    for flag in ["--version", "-v"] {
        let output = watchman_command()
            .arg(flag)
            .output()
            .expect("watchman version should run");
        assert!(output.status.success(), "{flag} failed: {output:?}");
        assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
    }
}

/// Runs `watchman -j <flags>` with `request` on stdin and discovery pointed at
/// `runtime_dir`, so the invocation cannot find (or spawn) a user daemon.
#[cfg(unix)]
fn run_json_command(runtime_dir: &Path, flags: &[&str], request: &str) -> std::process::Output {
    let mut child = watchman_command()
        .env("XDG_RUNTIME_DIR", runtime_dir)
        .env_remove("WATCHMAN_SOCK")
        .arg("-j")
        .args(flags)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("watchman cli request should run");
    child
        .stdin
        .as_mut()
        .expect("stdin should be piped")
        .write_all(request.as_bytes())
        .expect("json request write should succeed");
    child
        .wait_with_output()
        .expect("watchman cli request should finish")
}

#[cfg(unix)]
#[test]
fn binary_cli_request_mode_uses_client_mode_query_when_no_spawn_has_no_daemon() {
    let _state = process_state();
    let (_tmp, base) = temp_root();
    let runtime = runtime_dir(&base);
    let root = base.join("client-mode-root");
    std::fs::create_dir_all(root.join("nested")).unwrap();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    std::fs::write(root.join("nested/existing.txt"), b"existing\n").unwrap();

    let output = run_json_command(
        &runtime,
        &["--no-spawn"],
        &json!(["query", root, {"fields": ["name"]}]).to_string(),
    );
    assert!(output.status.success(), "cli request failed: {output:?}");

    let response: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("cli output should be json");
    assert!(
        response["files"]
            .as_array()
            .is_some_and(|files| files.contains(&json!("nested/existing.txt"))),
        "client mode query should crawl the working tree: {response:?}"
    );
}

#[cfg(unix)]
#[test]
fn binary_cli_request_mode_no_local_disables_client_mode_query() {
    let _state = process_state();
    let (_tmp, base) = temp_root();
    let runtime = runtime_dir(&base);
    let root = base.join("no-local-root");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

    let output = run_json_command(
        &runtime,
        &["--no-spawn", "--no-local"],
        &json!(["query", root, {"fields": ["name"]}]).to_string(),
    );
    assert!(
        !output.status.success(),
        "--no-local should disable client mode fallback when no daemon is available: {output:?}"
    );
}

#[cfg(unix)]
#[test]
fn binary_cli_request_mode_reports_cli_validated_errors_before_connecting() {
    let _state = process_state();
    let (_tmp, base) = temp_root();
    let runtime = runtime_dir(&base);

    let output = run_json_command(&runtime, &["--no-spawn", "--no-local"], r#"["get-config"]"#);
    assert!(
        !output.status.success(),
        "cli request unexpectedly succeeded: {output:?}"
    );

    let response: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("cli output should be json");
    assert_eq!(
        response["error"],
        "failed to validate command: wrong number of arguments"
    );
    assert_eq!(response["cli_validated"], true);
    assert_eq!(response["version"], watchman::PROTOCOL_VERSION);
    assert!(
        String::from_utf8_lossy(&output.stderr).trim().is_empty(),
        "unexpected stderr: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// One daemon answering `get-sockname` through every CLI spelling that reaches
/// a running daemon: discovery with and without `--no-spawn`, each output
/// encoding, and the compatibility flags that must be accepted and ignored.
#[cfg(unix)]
#[test]
fn binary_cli_request_mode_proxies_get_sockname_across_flag_and_encoding_spellings() {
    let _state = process_state();
    let daemon = Daemon::new();
    let _env = isolated_runtime_env(&daemon.dir);
    let running = daemon.start();
    wait_for_path(&watchman::daemon::discovery_file_path());
    let socket = daemon.socket.as_path();

    let cli = |args: &[&str]| {
        let output = watchman_command()
            .args(args)
            .output()
            .expect("watchman cli request should run");
        assert!(output.status.success(), "{args:?} failed: {output:?}");
        output.stdout
    };
    let sockname = socket.to_str().unwrap();

    assert_independent_sockname_response(
        &cli(&["--output-encoding", "bser-v2", "get-sockname"]),
        socket,
    );
    assert_independent_sockname_response(
        &cli(&["--no-spawn", "--output-encoding", "bser-v2", "get-sockname"]),
        socket,
    );

    let stdout = cli(&[
        "--server-encoding",
        "json",
        "--output-encoding",
        "bser-v2",
        "--sockname",
        sockname,
        "get-sockname",
    ]);
    assert!(
        stdout.starts_with(&[0, 2]),
        "expected bser-v2 CLI output framing, got {:?}",
        stdout.get(..8).unwrap_or(&stdout)
    );
    assert_independent_sockname_response(&stdout, socket);

    let stdout = cli(&["--output-encoding", "bser", "get-sockname"]);
    assert!(
        stdout.starts_with(&[0, 1]),
        "expected bser alias to use v1 framing, got: {:?}",
        stdout.get(..8).unwrap_or(&stdout)
    );
    let expected_sockname = socket.display().to_string();
    assert_eq!(
        decode_bser_v1_response(&stdout)
            .object_field(b"sockname")
            .and_then(IndependentBserValue::as_text),
        Some(expected_sockname.as_str())
    );

    let ignored_named_pipe = cli(&[
        "--named-pipe-path",
        "\\\\.\\pipe\\watchman-test",
        "--sockname",
        sockname,
        "get-sockname",
    ]);
    let response: serde_json::Value = serde_json::from_slice(&ignored_named_pipe).unwrap();
    assert_eq!(response["sockname"], expected_sockname);

    let compact = String::from_utf8(cli(&[
        "--pretty",
        "--no-pretty",
        "--sockname",
        sockname,
        "get-sockname",
    ]))
    .expect("cli output should be UTF-8");
    assert!(
        !compact.contains("\n  "),
        "expected compact JSON output after --no-pretty override, got: {compact}"
    );
    let response: serde_json::Value = serde_json::from_str(compact.trim()).unwrap();
    assert_eq!(response["sockname"], expected_sockname);

    let rejected = watchman_command()
        .args(["--output-encoding", "bser-v1", "get-sockname"])
        .output()
        .expect("watchman cli request should run");
    assert_eq!(rejected.status.code(), Some(64), "{rejected:?}");
    assert!(
        String::from_utf8_lossy(&rejected.stderr)
            .contains("Invalid encoding 'bser-v1', use one of json, bser or bser-v2"),
        "unexpected stderr: {:?}",
        String::from_utf8_lossy(&rejected.stderr)
    );

    running.shutdown();
}

/// `-j` requests are answered without waiting for stdin EOF, in both the JSON
/// and BSER request spellings, and a BSER request defaults the output to BSER.
#[cfg(unix)]
#[test]
fn binary_cli_request_mode_accepts_json_command_stdin() {
    let _state = process_state();
    let daemon = Daemon::new();
    let running = daemon.start();

    let json_request = br#"["get-sockname"]"#.to_vec();
    let bser_request = serde_bser::ser::serialize(Vec::new(), vec![json!("get-sockname")])
        .expect("bser request should serialize");
    for (name, request) in [("json", json_request), ("bser", bser_request)] {
        let mut child = watchman_command()
            .args(["-j", "--sockname"])
            .arg(&daemon.socket)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("watchman json-command request should start");
        let mut stdin = child.stdin.take().expect("stdin should be piped");
        stdin
            .write_all(&request)
            .expect("stdin request write should succeed");
        let mut finished_without_eof = false;
        wait_until(&format!("the {name} request to be answered"), || {
            finished_without_eof = child.try_wait().unwrap().is_some();
            finished_without_eof
        });
        assert!(
            finished_without_eof,
            "CLI waited for stdin EOF before responding to the {name} request"
        );
        drop(stdin);
        let output = child
            .wait_with_output()
            .expect("watchman json-command request should finish");
        assert!(output.status.success(), "cli request failed: {output:?}");

        if name == "json" {
            let response: serde_json::Value =
                serde_json::from_slice(&output.stdout).expect("cli output should be json");
            assert_eq!(response["sockname"], daemon.socket.display().to_string());
        } else {
            assert!(
                output.stdout.starts_with(&[0, 2]),
                "expected implicit bser-v2 output framing for bser-v2 stdin, got {:?}",
                output.stdout.get(..8).unwrap_or(&output.stdout)
            );
            assert_independent_sockname_response(&output.stdout, &daemon.socket);
        }
    }

    running.shutdown();
}

// A v2 response whose metadata contains both a Utf8String and a ByteString that
// spell the same bytes must stay distinguishable through the CLI: JSON keeps the
// explicit `$bytes` tag and BSER re-emits the original opcodes. Adversarial
// marker-prefixed and tag-shaped keys must survive unchanged.
#[cfg(unix)]
#[test]
fn cli_preserves_v2_response_byte_string_provenance() {
    let _state = process_state();

    let run = |output_encoding: &str| {
        let (_tmp, root) = temp_root();
        let socket = root.join("fake.sock");
        let server = common::spawn_server(&socket, &root, common::PLATFORM_WATCHER, 1);

        let output = watchman_command()
            .arg("--sockname")
            .arg(&socket)
            .args([
                "--server-encoding",
                "bser-v2",
                "--output-encoding",
                output_encoding,
                "value-distinctions",
            ])
            .output()
            .expect("cli run should start");
        assert!(
            output.status.success(),
            "cli {output_encoding} run failed: {output:?}"
        );
        server.join().expect("fake server should finish");
        output.stdout
    };

    let json_stdout = run("json");
    let response: serde_json::Value = serde_json::from_slice(&json_stdout).expect("json output");
    let metadata = response.get("metadata").expect("metadata");
    assert_eq!(metadata["text"], json!("hello"));
    assert_eq!(
        metadata["bytes"],
        json!({"$bytes": [104, 101, 108, 108, 111]})
    );
    assert_eq!(
        metadata["tag_shaped"],
        json!({"$bytes": [104, 101, 108, 108, 111]})
    );
    assert_eq!(
        metadata["\u{0}$bytes"],
        json!({"$bytes": [114, 97, 119]}),
        "adversarial marker-prefixed key must survive JSON rendering"
    );

    let bser_stdout = run("bser-v2");
    let (_, _, response) =
        decode_independent_bser_frame(&bser_stdout).expect("bser output should decode");
    let metadata = response.object_field(b"metadata").expect("metadata");
    assert_eq!(
        independent_string(metadata.object_field(b"text").expect("text")),
        (IndependentBserStringKind::Utf8, b"hello".to_vec())
    );
    assert_eq!(
        independent_string(metadata.object_field(b"bytes").expect("bytes")),
        (IndependentBserStringKind::Byte, b"hello".to_vec()),
        "a valid-UTF-8 byte string must keep the byte-string opcode"
    );
    assert!(
        matches!(
            metadata.object_field(b"tag_shaped"),
            Some(IndependentBserValue::Object(_))
        ),
        "a tag-shaped ordinary object must re-emit as an object"
    );
    assert_eq!(
        independent_string(metadata.object_field(b"\x00$bytes").expect("marker key")),
        (IndependentBserStringKind::Byte, b"raw".to_vec()),
        "adversarial marker-prefixed key must survive BSER rendering"
    );
}

#[cfg(unix)]
#[test]
fn binary_cli_request_mode_persistent_streams_live_subscription() {
    let _state = process_state();
    let daemon = Daemon::new();
    let root = daemon.watch_root();
    let running = daemon.start();
    let mut control = connect_unix_stream(&daemon.socket);
    control
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write_json_stream_request(&mut control, &json!(["watch", root]));
    assert!(
        read_json_stream_response(&mut control)
            .get("error")
            .is_none()
    );

    for encoding in ["json", "bser", "bser-v2"] {
        let mut child = watchman_command()
            .args([
                "-j",
                "--persistent",
                "--no-spawn",
                "--no-pretty",
                "--sockname",
            ])
            .arg(&daemon.socket)
            .args(["--server-encoding", encoding, "--output-encoding", encoding])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        writeln!(
            stdin,
            "{}",
            json!(["subscribe", root, encoding, {"fields": ["name"]}])
        )
        .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let mut reader = std::io::BufReader::new(stdout);
            loop {
                let response: anyhow::Result<serde_json::Value> = if encoding == "json" {
                    use std::io::BufRead;
                    let mut line = String::new();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => serde_json::from_str(&line).map_err(Into::into),
                    }
                } else {
                    serde_bser::from_reader(&mut reader)
                        .map(|value| watchman::protocol_value::from_bser_response(value, true))
                        .map_err(Into::into)
                };
                match response {
                    Ok(value) => {
                        if sender.send(value).is_err() {
                            break;
                        }
                    }
                    _ => break,
                }
            }
        });
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let ack = receiver
                .recv_timeout(Duration::from_secs(5))
                .expect("subscription acknowledgement must arrive while the session is open");
            assert_eq!(ack["subscribe"], encoding);
            let filename = format!("after-ack-{encoding}.txt");
            std::fs::write(root.join(&filename), b"changed after acknowledgement").unwrap();
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                let event = receiver
                    .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                    .expect("post-edit subscription event must arrive while the session is open");
                if event["files"]
                    .as_array()
                    .is_some_and(|files| files.contains(&json!(filename)))
                {
                    assert_eq!(event["subscription"], encoding);
                    break;
                }
            }
            assert!(child.try_wait().unwrap().is_none());
        }));
        child.kill().unwrap();
        child.wait().unwrap();
        drop(stdin);
        reader.join().unwrap();
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }
    drop(control);
    running.shutdown();
}

#[cfg(unix)]
#[test]
fn binary_cli_request_mode_persistent_waits_for_server_close() {
    let _state = process_state();
    let daemon = Daemon::new();
    let running = daemon.start();

    let mut child = watchman_command()
        .arg("--persistent")
        .arg("--sockname")
        .arg(&daemon.socket)
        .arg("get-sockname")
        .stdout(Stdio::piped())
        .spawn()
        .expect("watchman persistent request should start");

    // The response is printed as soon as it arrives; the process must stay
    // attached afterwards instead of exiting with it.
    let response = serde_json::Deserializer::from_reader(child.stdout.take().unwrap())
        .into_iter::<serde_json::Value>()
        .next()
        .expect("persistent request should print a response")
        .expect("cli output should be json");
    assert_eq!(response["sockname"], daemon.socket.display().to_string());
    assert!(
        child
            .try_wait()
            .expect("persistent child wait should succeed")
            .is_none(),
        "persistent request should remain attached until the server closes the socket"
    );

    running.shutdown();
    let status = child
        .wait()
        .expect("watchman persistent request should finish after shutdown");
    assert!(
        !status.success(),
        "persistent cli request should report EOF after shutdown: {status:?}"
    );
}

/// The CLI returns as soon as one complete response has arrived, even when the
/// server keeps the socket open, and reassembles a response that arrives in two
/// fragments.
#[cfg(unix)]
#[test]
fn binary_cli_request_mode_returns_after_complete_response_while_socket_stays_open() {
    let _state = process_state();
    let (_tmp, root) = temp_root();

    let mut servers = Vec::new();
    for encoding in ["json", "bser", "bser-v2"] {
        let socket = root.join(format!("{encoding}.sock"));
        let listener = UnixListener::bind(&socket).expect("fake server should bind");
        let response = match encoding {
            "json" => [
                serde_json::to_vec(&json!({"complete": true})).unwrap(),
                vec![b'\n'],
            ]
            .concat(),
            "bser" => serde_bser::serialize_v1(Vec::new(), json!({"complete": true}))
                .expect("v1 response should serialize"),
            _ => serde_bser::ser::serialize(Vec::new(), json!({"complete": true}))
                .expect("v2 response should serialize"),
        };
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("CLI should connect");
            let mut request = [0; 4096];
            assert!(stream.read(&mut request).expect("request should arrive") > 0);
            let split = response.len() / 2;
            stream
                .write_all(&response[..split])
                .expect("first response fragment should write");
            stream
                .flush()
                .expect("first response fragment should flush");
            // Let the client see the partial frame before the rest arrives.
            std::thread::sleep(Duration::from_millis(20));
            stream
                .write_all(&response[split..])
                .expect("second response fragment should write");
            stream
                .flush()
                .expect("second response fragment should flush");
            // Hold the connection open until the test releases it. A client
            // that waits for the connection to close times out here instead.
            release_rx.recv_timeout(Duration::from_secs(10)).is_ok()
        });
        servers.push((socket, encoding, release_tx, server));
    }

    let clients = servers
        .iter()
        .map(|(socket, encoding, _, _)| {
            let socket = socket.clone();
            let encoding = *encoding;
            std::thread::spawn(move || {
                let output = watchman_command()
                    .args(["--no-spawn", "--sockname"])
                    .arg(&socket)
                    .args(["--server-encoding", encoding, "version"])
                    .output()
                    .expect("CLI request should run");
                (encoding, output)
            })
        })
        .collect::<Vec<_>>();
    let outputs = clients
        .into_iter()
        .map(|client| client.join().expect("CLI thread should finish"))
        .collect::<Vec<_>>();

    for (_, _, release, server) in servers {
        release.send(()).ok();
        assert!(
            server.join().expect("fake server should finish"),
            "the CLI kept waiting for the open connection to close"
        );
    }
    for (encoding, output) in outputs {
        assert!(
            output.status.success(),
            "{encoding} CLI request failed: {output:?}"
        );
        let response: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("CLI output should be JSON");
        assert_eq!(response["complete"], true);
    }
}

/// A CLI invocation with no daemon running spawns one, answers the request, and
/// leaves the daemon reachable through the published discovery file.
#[cfg(unix)]
#[test]
fn binary_cli_request_mode_auto_spawns_daemon_when_discovery_is_missing() {
    let _state = process_state();
    let daemon = Daemon::new();
    let _env = isolated_runtime_env(&daemon.dir);
    let discovery = watchman::daemon::discovery_file_path();
    let socket = watchman::daemon::default_socket_path();
    let running = RunningDaemon::attach(&socket, None);

    let output = watchman_command()
        .args(["--output-encoding", "bser-v2", "get-sockname"])
        .output()
        .expect("watchman cli request should auto-spawn");
    assert!(output.status.success(), "cli request failed: {output:?}");

    assert_independent_sockname_response(&output.stdout, &socket);
    wait_for_path(&discovery);

    running.shutdown();
    wait_for_absence(&discovery);
}

#[cfg(unix)]
#[test]
fn binary_cli_request_auto_spawns_at_watchman_sock_in_clean_environment() {
    let _state = process_state();
    let daemon = Daemon::new();
    let _env = isolated_runtime_env(&daemon.dir);
    let discovery = watchman::daemon::discovery_file_path();
    let running = RunningDaemon::attach(&daemon.socket, None);
    let config = daemon.dir.join("watchman.json");
    std::fs::write(&config, b"{}\n").expect("write empty global config");

    let output = watchman_command()
        .env_clear()
        .env("XDG_RUNTIME_DIR", &daemon.dir)
        .env("WATCHMAN_CONFIG_FILE", &config)
        .env("WATCHMAN_SOCK", &daemon.socket)
        .args(["--output-encoding", "bser-v2", "get-sockname"])
        .output()
        .expect("watchman CLI should launch without PATH discovery");
    assert!(
        output.status.success(),
        "WATCHMAN_SOCK request should auto-spawn successfully: {output:?}"
    );
    assert_independent_sockname_response(&output.stdout, &daemon.socket);
    wait_for_path(&discovery);
    assert_eq!(
        std::fs::read_to_string(&discovery)
            .expect("spawned daemon should publish discovery")
            .trim(),
        daemon.socket.display().to_string()
    );

    running.shutdown();
    wait_for_absence(&discovery);
}

#[cfg(unix)]
#[test]
fn binary_cli_request_mode_explicit_sockname_auto_spawns_daemon() {
    let _state = process_state();
    let daemon = Daemon::new();
    let _env = isolated_runtime_env(&daemon.dir);
    let running = RunningDaemon::attach(&daemon.socket, Some(&daemon.pidfile));

    let output = watchman_command()
        .arg("--sockname")
        .arg(&daemon.socket)
        .arg("--pidfile")
        .arg(&daemon.pidfile)
        .arg("--logfile")
        .arg(&daemon.logfile)
        .arg("--statefile")
        .arg(&daemon.statefile)
        .args(["--output-encoding", "bser-v2", "get-sockname"])
        .output()
        .expect("watchman cli request should auto-spawn with explicit sockname");
    assert!(output.status.success(), "cli request failed: {output:?}");

    assert_independent_sockname_response(&output.stdout, &daemon.socket);
    wait_for_path(&daemon.pidfile);

    running.shutdown();
}

#[cfg(unix)]
#[test]
fn binary_cli_request_mode_no_spawn_uses_default_socket_when_discovery_is_missing() {
    let _state = process_state();
    let mut daemon = Daemon::new();
    let _env = isolated_runtime_env(&daemon.dir);
    let discovery = watchman::daemon::discovery_file_path();
    daemon.socket = watchman::daemon::default_socket_path();
    let running = daemon.start();
    wait_for_path(&discovery);
    std::fs::remove_file(&discovery).expect("discovery file should be removable");

    let output = watchman_command()
        .args(["--no-spawn", "--output-encoding", "bser-v2", "get-sockname"])
        .output()
        .expect("watchman cli request should run without spawning");
    assert!(output.status.success(), "cli request failed: {output:?}");

    assert_independent_sockname_response(&output.stdout, &daemon.socket);
    running.shutdown();
}

#[cfg(unix)]
#[test]
fn binary_cli_request_mode_prints_multiple_json_envelopes() {
    let _state = process_state();
    let daemon = Daemon::new();
    let root = daemon.watch_root();
    let running = daemon.start();

    let watch_output = watchman_command()
        .arg("--sockname")
        .arg(&daemon.socket)
        .args(["watch-project"])
        .arg(&root)
        .output()
        .expect("watch-project cli request should run");
    assert!(
        watch_output.status.success(),
        "watch-project cli request failed: {watch_output:?}"
    );

    let mut subscribe_process = watchman_command()
        .args(["--json-command", "--sockname"])
        .arg(&daemon.socket)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("subscribe cli request should start");
    subscribe_process
        .stdin
        .as_mut()
        .expect("subscribe stdin should be piped")
        .write_all(
            &serde_json::to_vec(&json!([
                "subscribe",
                root.clone(),
                "cli-sub",
                {"fields": ["name"]}
            ]))
            .unwrap(),
        )
        .expect("subscribe request write should succeed");
    let subscribe_output = subscribe_process
        .wait_with_output()
        .expect("subscribe cli request should finish");
    assert!(
        subscribe_output.status.success(),
        "subscribe cli request failed: {subscribe_output:?}"
    );

    let lines = String::from_utf8(subscribe_output.stdout)
        .unwrap()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(lines.len(), 2, "expected subscribe ack and unilateral");
    assert_eq!(lines[0]["subscribe"], "cli-sub");
    assert_eq!(lines[1]["subscription"], "cli-sub");
    assert_eq!(lines[1]["unilateral"], true);

    running.shutdown();
}

/// Foreground startup with no listener path binds the default socket in the
/// runtime directory, ignoring a Windows named-pipe path.
#[cfg(unix)]
#[test]
fn binary_foreground_without_socket_uses_default_runtime_socket() {
    let _state = process_state();
    let cases: [(&str, &[&str]); 2] = [
        ("no listener flags", &[]),
        (
            "named-pipe-path only",
            &["--named-pipe-path", "\\\\.\\pipe\\watchman-test"],
        ),
    ];
    for (name, extra) in cases {
        let daemon = Daemon::new();
        let _env = isolated_runtime_env(&daemon.dir);
        let socket = watchman::daemon::default_socket_path();

        let status = watchman_command()
            .args(["--foreground", "--no-save-state", "--pidfile"])
            .arg(&daemon.pidfile)
            .args(extra)
            .env("WATCHMAN_RUST_EXIT_AFTER_BIND", "1")
            .status()
            .expect("watchman binary should launch with default runtime socket");
        assert!(status.success(), "{name}: daemon should start");
        assert!(socket.exists(), "{name}: default runtime socket missing");
        assert!(daemon.pidfile.exists(), "{name}: pidfile missing");
    }
}

#[cfg(windows)]
#[test]
fn binary_foreground_without_named_pipe_uses_default_named_pipe() {
    let _state = process_state();

    let status = watchman_command()
        .arg("--foreground")
        .env("WATCHMAN_RUST_EXIT_AFTER_BIND", "1")
        .status()
        .expect("watchman binary should launch with the default named pipe");
    assert!(
        status.success(),
        "daemon should start with the default named pipe"
    );
}

#[cfg(unix)]
#[test]
fn binary_accepts_bare_sockname_alias_for_daemon_startup() {
    let _state = process_state();
    let daemon = Daemon::new();
    let _env = isolated_runtime_env(&daemon.dir);
    let discovery = watchman::daemon::discovery_file_path();

    let status = watchman_command()
        .arg(format!("--sockname={}", daemon.socket.display()))
        .env("WATCHMAN_RUST_EXIT_AFTER_BIND", "1")
        .status()
        .expect("watchman binary should launch with bare sockname alias");
    assert!(
        status.success(),
        "daemon launcher should accept bare sockname alias"
    );

    // The daemon exits right after binding, so the socket file is all that remains.
    wait_for_path(&daemon.socket);
    wait_for_path(&discovery);
    let published = std::fs::read_to_string(&discovery).expect("discovery file should be readable");
    assert_eq!(published.trim(), daemon.socket.display().to_string());
}

#[cfg(unix)]
#[test]
fn binary_bare_sockname_alias_reconnects_to_running_daemon_with_same_spawn_flags() {
    let _state = process_state();
    let daemon = Daemon::new();
    let _env = isolated_runtime_env(&daemon.dir);
    let running = RunningDaemon::attach(&daemon.socket, Some(&daemon.pidfile));
    let invoke = || {
        watchman_command()
            .arg("--sockname")
            .arg(&daemon.socket)
            .arg("--pidfile")
            .arg(&daemon.pidfile)
            .arg("--logfile")
            .arg(&daemon.logfile)
            .arg("--statefile")
            .arg(&daemon.statefile)
            .output()
            .expect("watchman should launch or connect")
    };

    let first = invoke();
    assert!(first.status.success(), "first invocation failed: {first:?}");
    common::wait_for_socket(&daemon.socket);
    wait_for_path(&daemon.pidfile);

    let second = invoke();
    assert!(
        second.status.success(),
        "second invocation should reconnect instead of failing: {second:?}"
    );
    assert!(
        second.stdout.is_empty(),
        "null command should not emit stdout: {:?}",
        String::from_utf8_lossy(&second.stdout)
    );

    running.shutdown();
}

#[cfg(unix)]
#[test]
fn binary_without_command_spawns_default_daemon_without_output() {
    let _state = process_state();
    let daemon = Daemon::new();
    let _env = isolated_runtime_env(&daemon.dir);
    let socket = watchman::daemon::default_socket_path();
    let discovery = watchman::daemon::discovery_file_path();
    let running = RunningDaemon::attach(&socket, None);

    let output = watchman_command()
        .output()
        .expect("watchman null command should run");
    assert!(
        output.status.success(),
        "null command should auto-spawn successfully: {output:?}"
    );
    assert!(
        output.stdout.is_empty(),
        "null command should not write stdout"
    );
    assert!(
        output.stderr.is_empty(),
        "null command should not write stderr"
    );
    common::wait_for_socket(&socket);
    wait_for_path(&discovery);

    running.shutdown();
    wait_for_absence(&discovery);
}

#[cfg(unix)]
#[test]
fn binary_logs_malformed_selected_global_config_and_listens() {
    let _state = process_state();
    let daemon = Daemon::new();
    std::fs::write(
        daemon.dir.join("watchman.json"),
        b"{\"root_files\":[\".git\",]}\n",
    )
    .unwrap();

    let child = watchman_command()
        .env("WATCHMAN_CONFIG_FILE", daemon.dir.join("watchman.json"))
        .env("XDG_RUNTIME_DIR", &daemon.dir)
        .args(["--foreground", "--sockname"])
        .arg(&daemon.socket)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("watchman binary should start");

    common::wait_for_socket(&daemon.socket);
    send_shutdown_server(&daemon.socket);
    let output = child
        .wait_with_output()
        .expect("watchman binary should exit after shutdown");

    assert!(
        output.status.success(),
        "malformed global config must not prevent daemon startup: {output:?}"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("failed to parse json"),
        "startup warning should identify malformed config: {output:?}"
    );
    assert!(
        !daemon.socket.exists(),
        "daemon should remove its listener after shutdown"
    );
}

#[cfg(unix)]
#[test]
fn sigterm_and_sigint_share_stop_state() {
    let _state = process_state();
    signals::handle_signal_for_test(libc::SIGTERM);
    assert!(signals::should_stop());

    signals::reset_stop_state_for_test();
    signals::handle_signal_for_test(libc::SIGINT);
    assert!(signals::should_stop());
}

#[cfg(unix)]
#[test]
fn shutdown_server_cleans_runtime_artifacts() {
    let _state = process_state();
    let daemon = Daemon::new();
    daemon.spawn_foreground().shutdown();
}

#[cfg(unix)]
#[test]
fn foreground_owner_only_startup_accepts_real_client_request() {
    let _state = process_state();
    let daemon = Daemon::new();
    let foreground = daemon.spawn_foreground();

    let directory = std::fs::metadata(&daemon.dir).unwrap();
    let socket_metadata = std::fs::metadata(&daemon.socket).unwrap();
    assert_eq!(directory.uid(), Uid::effective().as_raw());
    assert_eq!(directory.mode() & 0o7777, 0o2700);
    assert_eq!(socket_metadata.uid(), Uid::effective().as_raw());
    assert_eq!(socket_metadata.mode() & 0o777, 0o600);

    let response = send_json_request(&daemon.socket, &json!(["get-sockname"]));
    assert_eq!(
        response["sockname"],
        json!(daemon.socket.display().to_string())
    );

    foreground.shutdown();
}

#[cfg(unix)]
#[test]
fn sigterm_allows_socket_rebind() {
    let _state = process_state();
    let daemon = Daemon::new();
    let mut foreground = daemon.spawn_foreground();

    signals::handle_signal_for_test(libc::SIGTERM);
    foreground.join();

    assert!(
        UnixStream::connect(&daemon.socket).is_err(),
        "server should no longer be accepting"
    );

    signals::reset_stop_state_for_test();
    let _bind_exit = EnvVarGuard::set("WATCHMAN_RUST_EXIT_AFTER_BIND", "1");
    run_foreground(socket_args(daemon.socket.clone(), daemon.pidfile.clone()))
        .expect("socket path should be reusable after sigterm cleanup");
}

#[cfg(unix)]
#[test]
fn sighup_does_not_stop_foreground_daemon() {
    let _state = process_state();
    let daemon = Daemon::new();
    let config = daemon.dir.join("sighup.json");
    std::fs::write(&config, b"{}\n").unwrap();
    let _config = common::GlobalConfig::load(&config);
    let foreground = daemon.spawn_foreground();

    signals::handle_signal_for_test(libc::SIGHUP);
    assert!(signals::should_reload());
    assert!(!signals::should_stop());

    let response = send_json_request(&daemon.socket, &json!(["get-pid"]));
    assert!(
        response["pid"].is_number(),
        "unexpected response: {response}"
    );

    foreground.shutdown();
}

#[cfg(unix)]
#[test]
fn daemon_round_trips_bser_v1_requests_on_one_connection() {
    const GET_PID_V1_REQUEST: &[u8] =
        b"\x00\x01\x05\x0d\x00\x00\x00\x00\x03\x01\x02\x03\x07get-pid";

    let _state = process_state();
    let daemon = Daemon::new();
    let mut foreground = daemon.spawn_foreground();

    let mut stream = connect_unix_stream(&daemon.socket);
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("stream timeout should be configurable");

    stream
        .write_all(GET_PID_V1_REQUEST)
        .expect("get-pid write should succeed");
    let pid_response = read_bser_frame(&mut stream);
    assert_eq!(&pid_response[..3], &[0, 1, 0x05]);
    assert!(
        decode_bser_v1_response(&pid_response)
            .object_field(b"pid")
            .and_then(IndependentBserValue::as_integer)
            .is_some()
    );

    stream
        .write_all(&encode_bser_v1(&[
            json!("version"),
            json!({"required": ["bser-v2"]}),
        ]))
        .expect("version write should succeed");
    let version_response = read_bser_frame(&mut stream);
    assert_eq!(&version_response[..3], &[0, 1, 0x05]);
    assert_eq!(
        decode_bser_v1_response(&version_response)
            .object_field(b"capabilities")
            .and_then(|value| value.object_field(b"bser-v2"))
            .and_then(IndependentBserValue::as_bool),
        Some(true)
    );

    stream
        .write_all(&encode_bser_v1(&[json!("shutdown-server")]))
        .expect("shutdown write should succeed");
    let shutdown_response = read_bser_frame(&mut stream);
    assert_eq!(
        decode_bser_v1_response(&shutdown_response)
            .object_field(b"shutdown-server")
            .and_then(IndependentBserValue::as_bool),
        Some(true)
    );

    drop(stream);
    foreground.join();
}

#[cfg(unix)]
#[test]
fn daemon_rejects_invalid_json_subscriptions_without_cross_client_delivery() {
    let _state = process_state();
    let daemon = Daemon::new();
    let root = daemon.watch_root();
    std::fs::write(root.join("tracked.txt"), b"tracked").unwrap();
    let foreground = daemon.spawn_foreground();

    let mut primary = connect_unix_stream(&daemon.socket);
    let mut independent = connect_unix_stream(&daemon.socket);
    primary
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    independent
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();

    write_json_stream_request(&mut primary, &json!(["watch", root.clone()]));
    let _watch = read_json_stream_response(&mut primary);

    write_json_stream_request(
        &mut primary,
        &json!(["subscribe", root.clone(), "first", {"fields": ["name"]}]),
    );
    let first_ack = read_json_stream_response(&mut primary);
    assert_eq!(first_ack["subscribe"], json!("first"));
    let first_initial = read_json_stream_response(&mut primary);
    assert_eq!(first_initial["subscription"], json!("first"));

    write_json_stream_request(
        &mut primary,
        &json!([
            "subscribe",
            root.clone(),
            "retry",
            {"fields": ["name"], "expression": ["unknown"]}
        ]),
    );
    let invalid = read_json_stream_response(&mut primary);
    assert!(invalid["error"].is_string());
    assert!(invalid.get("subscribe").is_none());
    assert!(invalid.get("unilateral").is_none());
    assert_next_response_is_pid(&mut primary);

    write_json_stream_request(
        &mut primary,
        &json!(["subscribe", root.clone(), "retry", {"fields": ["name"]}]),
    );
    let retry_ack = read_json_stream_response(&mut primary);
    assert_eq!(retry_ack["subscribe"], json!("retry"));
    let retry_initial = read_json_stream_response(&mut primary);
    assert_eq!(retry_initial["subscription"], json!("retry"));

    write_json_stream_request(
        &mut independent,
        &json!([
            "subscribe",
            root.clone(),
            "independent",
            {"fields": ["name", 42]}
        ]),
    );
    let independent_invalid = read_json_stream_response(&mut independent);
    assert!(independent_invalid["error"].is_string());
    assert_next_response_is_pid(&mut independent);

    write_json_stream_request(
        &mut independent,
        &json!(["debug-get-subscriptions", root.clone()]),
    );
    let independent_before_retry = read_json_stream_response(&mut independent);
    assert_eq!(independent_before_retry["subscriptions"], json!([]));

    write_json_stream_request(
        &mut independent,
        &json!(["subscribe", root.clone(), "independent", {"fields": ["name"]}]),
    );
    let independent_ack = read_json_stream_response(&mut independent);
    assert_eq!(independent_ack["subscribe"], json!("independent"));
    let independent_initial = read_json_stream_response(&mut independent);
    assert_eq!(independent_initial["subscription"], json!("independent"));

    write_json_stream_request(
        &mut primary,
        &json!(["debug-get-subscriptions", root.clone()]),
    );
    let primary_subscriptions = read_json_stream_response(&mut primary);
    let primary_names = primary_subscriptions["subscriptions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|subscription| subscription["name"].clone())
        .collect::<Vec<_>>();
    assert_eq!(primary_names, vec![json!("first"), json!("retry")]);

    drop(primary);
    drop(independent);
    foreground.shutdown();
}

/// A rejected request must produce exactly one error: the next frame on the
/// connection answers the following request rather than a stray delivery.
#[cfg(unix)]
fn assert_next_response_is_pid(stream: &mut UnixStream) {
    write_json_stream_request(stream, &json!(["get-pid"]));
    let response = read_json_stream_response(stream);
    assert!(
        response["pid"].is_number(),
        "unexpected extra frame after a rejected request: {response}"
    );
}

#[cfg(unix)]
#[test]
fn daemon_trigger_dispatch_waits_for_configured_settle_period() {
    let _state = process_state();
    let daemon = Daemon::new();
    let root = daemon.dir.join("settle-root");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join(".watchmanconfig"), br#"{"settle":4000}"#).unwrap();
    std::fs::write(root.join("tracked.txt"), b"tracked").unwrap();

    let marker = daemon.dir.join("trigger-marker.txt");
    let script = daemon.dir.join("trigger.sh");
    common::write_executable(
        &script,
        format!("#!/bin/sh\nprintf 'run\\n' >> '{}'\n", marker.display()),
    );
    let foreground = daemon.spawn_foreground();

    let mut client = connect_unix_stream(&daemon.socket);
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("stream timeout should be configurable");

    write_json_stream_request(&mut client, &json!(["watch", root.clone()]));
    let watch = read_json_stream_response(&mut client);
    assert!(watch["watch"].is_string(), "watch response: {watch}");
    #[cfg(target_os = "macos")]
    assert_eq!(
        watch["watcher"],
        json!("fsevents"),
        "the macOS settling scenario must use the native watcher: {watch}"
    );

    write_json_stream_request(
        &mut client,
        &json!([
            "trigger",
            root.clone(),
            {
                "name": "settle-trigger",
                "command": [script],
                "expression": ["suffix", "txt"],
            }
        ]),
    );
    let trigger = read_json_stream_response(&mut client);
    assert_eq!(trigger["triggerid"], json!("settle-trigger"));

    // Registering a trigger evaluates the current tree once.
    wait_for_path(&marker);
    std::fs::remove_file(&marker).unwrap();

    // Writing `a.txt` starts the configured quiet window. While the trigger
    // work is pending, an independent client must still be served and the
    // trigger must not have fired yet.
    std::fs::write(root.join("a.txt"), b"a").unwrap();
    let probe_start = std::time::Instant::now();
    let healthy_response = send_json_request(&daemon.socket, &json!(["get-pid"]));
    assert!(
        healthy_response["pid"].is_number(),
        "independent client response: {healthy_response}"
    );
    assert!(
        !marker.exists(),
        "an independent client must be served while trigger work is pending"
    );

    // Place the second event about 2.5s after the first regardless of how long
    // the probe took, so a later event genuinely restarts the quiet period
    // rather than letting the first event's window elapse. A daemon that
    // restarts its quiet timer fires near 6.5s; one that does not fires near
    // 4s. Asserting at 4.5s only passes for the restarting daemon.
    std::thread::sleep(Duration::from_millis(2500).saturating_sub(probe_start.elapsed()));
    std::fs::write(root.join("b.txt"), b"b").unwrap();
    std::thread::sleep(Duration::from_millis(4500).saturating_sub(probe_start.elapsed()));
    assert!(
        !marker.exists(),
        "a later watcher event must restart the configured settle period"
    );

    wait_until("the trigger to run after the settle period", || {
        marker.exists()
    });

    drop(client);
    foreground.shutdown();
}

#[cfg(unix)]
#[test]
fn daemon_preserves_v2_capabilities_for_success_error_and_delayed_unilateral() {
    let _state = process_state();
    let daemon = Daemon::new();
    let root = daemon.watch_root();
    let foreground = ForegroundDaemon::spawn(Args {
        no_save_state: true,
        ..socket_args(daemon.socket.clone(), daemon.pidfile.clone())
    });

    for capabilities in 0..=3 {
        let mut stream = connect_unix_stream(&daemon.socket);
        stream
            .set_read_timeout(Some(Duration::from_millis(100)))
            .expect("stream timeout should be configurable");
        let mut roundtrip = |request: serde_json::Value| {
            write_v2_request(&mut stream, capabilities, &request);
            decode_v2_frame(&read_bser_frame_with_timeout(
                &mut stream,
                Duration::from_secs(15),
            ))
        };

        let watch = roundtrip(json!(["watch-project", root]));
        assert_v2_header_and_string_contract(
            &watch,
            capabilities,
            expected_normal_string_kind(capabilities),
        );

        let success = roundtrip(json!(["version"]));
        assert_v2_header_and_string_contract(
            &success,
            capabilities,
            expected_normal_string_kind(capabilities),
        );
        assert!(success.value.object_field(b"version").is_some());

        let error = roundtrip(json!(["command-that-does-not-exist"]));
        assert_v2_header_and_string_contract(
            &error,
            capabilities,
            expected_error_string_kind(capabilities),
        );
        assert!(error.value.object_field(b"error").is_some());

        let subscription = format!("capability-{capabilities}");
        let invalid_subscribe = roundtrip(json!(["subscribe", root, subscription, {
            "fields": ["name"],
            "expression": ["unknown"]
        }]));
        assert_v2_header_and_string_contract(
            &invalid_subscribe,
            capabilities,
            expected_error_string_kind(capabilities),
        );
        assert!(invalid_subscribe.value.object_field(b"error").is_some());
        assert!(invalid_subscribe.value.object_field(b"subscribe").is_none());
        assert!(
            invalid_subscribe
                .value
                .object_field(b"unilateral")
                .is_none()
        );

        let subscribe_ack =
            roundtrip(json!(["subscribe", root, subscription, {"fields": ["name"]}]));
        assert_v2_header_and_string_contract(
            &subscribe_ack,
            capabilities,
            expected_normal_string_kind(capabilities),
        );
        let initial = decode_v2_frame(&read_bser_frame_with_timeout(
            &mut stream,
            Duration::from_secs(15),
        ));
        assert_v2_header_and_string_contract(
            &initial,
            capabilities,
            expected_normal_string_kind(capabilities),
        );

        write_v2_request(&mut stream, capabilities, &json!(["debug-recrawl", root]));
        let recrawl_ack = decode_v2_frame(&read_bser_frame_with_timeout(
            &mut stream,
            Duration::from_secs(15),
        ));
        assert_v2_header_and_string_contract(
            &recrawl_ack,
            capabilities,
            expected_normal_string_kind(capabilities),
        );
        let delayed = decode_v2_frame(&read_bser_frame_with_timeout(
            &mut stream,
            Duration::from_secs(15),
        ));
        assert_v2_header_and_string_contract(
            &delayed,
            capabilities,
            expected_normal_string_kind(capabilities),
        );
        assert_eq!(
            delayed
                .value
                .object_field(b"subscription")
                .and_then(IndependentBserValue::as_text),
            Some(subscription.as_str())
        );
        assert_eq!(
            delayed
                .value
                .object_field(b"unilateral")
                .and_then(IndependentBserValue::as_bool),
            Some(true)
        );
    }

    foreground.shutdown();
}

#[cfg(unix)]
fn bser_byte_string(bytes: &[u8]) -> serde_bser::value::Value {
    serde_bser::value::Value::ByteString(serde_bser::bytestring::ByteString::from(bytes.to_vec()))
}

#[cfg(unix)]
fn write_v1_request(stream: &mut UnixStream, value: &impl serde::Serialize) {
    stream
        .write_all(&encode_bser_v1(value))
        .expect("BSER v1 request write should succeed");
}

#[cfg(unix)]
fn independent_string(value: &IndependentBserValue) -> (IndependentBserStringKind, Vec<u8>) {
    match value {
        IndependentBserValue::String(string) => (string.kind, string.bytes.clone()),
        other => panic!("expected a string value, got {other:?}"),
    }
}

#[cfg(unix)]
fn file_field_values(response: &IndependentBserValue, field: &[u8]) -> Vec<IndependentBserString> {
    response
        .object_field(b"files")
        .and_then(IndependentBserValue::as_array)
        .unwrap_or_default()
        .iter()
        .filter_map(|file| match file {
            // A singleton field selection renders the bare scalar value.
            IndependentBserValue::String(string) => Some(string.clone()),
            _ => file
                .object_field(field)
                .and_then(IndependentBserValue::string)
                .cloned(),
        })
        .collect()
}

// Reads frames until the subscription unilateral for the given state key
// arrives. Acknowlegements, unrelated files batches, and coalesced state events
// for other states are skipped, so the assertion is about this state event's
// metadata, not frame interleaving.
#[cfg(unix)]
fn read_state_unilateral(
    stream: &mut UnixStream,
    command: &[u8],
    state: &[u8],
) -> IndependentBserValue {
    for _ in 0..16 {
        let (_, _, frame) = decode_independent_bser_frame(&read_bser_frame(stream))
            .expect("state response frame should decode");
        assert!(
            frame.object_field(b"error").is_none(),
            "state request failed: {frame:?}"
        );
        if matches!(
            frame.object_field(b"unilateral"),
            Some(IndependentBserValue::Bool(true))
        ) && frame
            .object_field(command)
            .and_then(IndependentBserValue::as_text)
            == std::str::from_utf8(state).ok()
        {
            return frame;
        }
    }
    panic!("timed out waiting for a {state:?} state unilateral");
}

/// Creates `root` with an empty `.watchmanconfig`.
#[cfg(unix)]
fn watched_dir(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    std::fs::write(path.join(".watchmanconfig"), b"{}\n").unwrap();
}

// Unix path bytes are opaque: two distinct non-UTF-8 names and a literal
// `\xff` filename must stay three distinct BSER byte strings, and a symlink
// target must come back with its exact bytes.
#[cfg(unix)]
#[test]
#[cfg_attr(target_os = "macos", ignore = "APFS rejects non-UTF-8 file names")]
fn daemon_carries_byte_path_names_and_symlink_targets_on_the_wire() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let _state = process_state();
    let daemon = Daemon::new();
    let root = daemon.dir.join("byte-paths-root");
    watched_dir(&root);
    std::fs::write(root.join(OsStr::from_bytes(b"bad\xff")), b"a").unwrap();
    std::fs::write(root.join(OsStr::from_bytes(b"bad\xfe")), b"b").unwrap();
    std::fs::write(root.join("bad\\xff"), b"c").unwrap();
    std::os::unix::fs::symlink(OsStr::from_bytes(b"target\xff"), root.join("link_ff")).unwrap();
    std::os::unix::fs::symlink(OsStr::from_bytes(b"target\xfe"), root.join("link_fe")).unwrap();
    let foreground = daemon.spawn_foreground();

    let mut stream = connect_unix_stream(&daemon.socket);
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("stream timeout should be configurable");

    write_v1_request(&mut stream, &json!(["watch", root]));
    let watch = decode_bser_v1_response(&read_bser_frame(&mut stream));
    assert!(
        watch.object_field(b"error").is_none(),
        "watch failed: {watch:?}"
    );

    write_v1_request(
        &mut stream,
        &json!([
            "query",
            root,
            {"fields": ["name"], "expression": ["match", "bad*"], "sync_timeout": 60000}
        ]),
    );
    let names_response = decode_bser_v1_response(&read_bser_frame(&mut stream));
    assert!(
        names_response.object_field(b"error").is_none(),
        "byte-path query failed: {names_response:?}"
    );
    let names = file_field_values(&names_response, b"name");
    assert_eq!(
        names.len(),
        3,
        "match should select the three bad* names: {names_response:?}"
    );
    assert!(
        names
            .iter()
            .all(|name| name.kind == IndependentBserStringKind::Byte),
        "BSER v1 strings must be byte strings, got {names:?}"
    );
    let mut bytes: Vec<Vec<u8>> = names.iter().map(|name| name.bytes.clone()).collect();
    bytes.sort();
    assert_eq!(
        bytes,
        vec![
            b"bad\\xff".to_vec(),
            b"bad\xfe".to_vec(),
            b"bad\xff".to_vec(),
        ],
        "the two invalid names and the literal backslash name must stay distinct"
    );

    write_v1_request(
        &mut stream,
        &json!([
            "query",
            root,
            {"fields": ["name", "symlink_target"], "expression": ["match", "link*"], "sync_timeout": 60000}
        ]),
    );
    let links_response = decode_bser_v1_response(&read_bser_frame(&mut stream));
    let link_files = links_response
        .object_field(b"files")
        .and_then(IndependentBserValue::as_array)
        .expect("links query should contain files");
    assert_eq!(link_files.len(), 2);
    let mut targets: Vec<(Vec<u8>, Vec<u8>)> = link_files
        .iter()
        .map(|file| {
            let (name_kind, name) =
                independent_string(file.object_field(b"name").expect("link name"));
            let (target_kind, target) = independent_string(
                file.object_field(b"symlink_target")
                    .expect("symlink target"),
            );
            assert_eq!(name_kind, IndependentBserStringKind::Byte);
            assert_eq!(target_kind, IndependentBserStringKind::Byte);
            (name, target)
        })
        .collect();
    targets.sort();
    assert_eq!(
        targets,
        vec![
            (b"link_fe".to_vec(), b"target\xfe".to_vec()),
            (b"link_ff".to_vec(), b"target\xff".to_vec()),
        ]
    );

    // Capability 0 keeps ordinary UTF-8 strings as UTF-8 opcodes, while bytes
    // that cannot be UTF-8 must still be emitted as byte strings.
    write_v2_request(
        &mut stream,
        0,
        &json!([
            "query",
            root,
            {"fields": ["name"], "expression": ["match", "bad*"], "sync_timeout": 60000}
        ]),
    );
    let v2 = decode_v2_frame(&read_bser_frame(&mut stream));
    let v2_names = file_field_values(&v2.value, b"name");
    assert_eq!(v2_names.len(), 3);
    let literal = v2_names
        .iter()
        .find(|name| name.bytes == b"bad\\xff")
        .expect("literal backslash name should be returned");
    assert_eq!(
        literal.kind,
        IndependentBserStringKind::Utf8,
        "valid UTF-8 must keep the negotiated UTF-8 opcode"
    );
    for invalid in v2_names.iter().filter(|name| name.bytes != b"bad\\xff") {
        assert_eq!(
            invalid.kind,
            IndependentBserStringKind::Byte,
            "invalid bytes must be byte strings regardless of capability: {invalid:?}"
        );
    }

    drop(stream);
    foreground.shutdown();
}

// A root argument delivered as a BSER byte string carries Unix path bytes that
// are not valid UTF-8; the daemon must resolve it without any lossy conversion.
#[cfg(unix)]
#[test]
#[cfg_attr(target_os = "macos", ignore = "APFS rejects non-UTF-8 file names")]
fn daemon_accepts_a_byte_string_root_argument_losslessly() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let _state = process_state();
    let daemon = Daemon::new();
    let root = daemon.dir.join(OsStr::from_bytes(b"root\xff"));
    watched_dir(&root);
    std::fs::write(root.join("tracked.txt"), b"x").unwrap();
    let foreground = daemon.spawn_foreground();

    let mut stream = connect_unix_stream(&daemon.socket);
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("stream timeout should be configurable");

    let root_bytes = root.as_os_str().as_bytes().to_vec();
    let watch_project = serde_bser::value::Value::Array(vec![
        bser_byte_string(b"watch-project"),
        bser_byte_string(&root_bytes),
    ]);
    write_v1_request(&mut stream, &watch_project);
    let watch = decode_bser_v1_response(&read_bser_frame(&mut stream));
    assert!(
        watch.object_field(b"error").is_none(),
        "watch-project failed: {watch:?}"
    );
    let watched = watch
        .object_field(b"watch")
        .and_then(IndependentBserValue::string)
        .expect("watch-project should return the watched root");
    assert_eq!(watched.kind, IndependentBserStringKind::Byte);
    assert_eq!(watched.bytes, root_bytes);

    let mut query_fields = std::collections::HashMap::new();
    query_fields.insert(
        "fields".to_string(),
        serde_bser::value::Value::Array(vec![bser_byte_string(b"name")]),
    );
    query_fields.insert(
        "sync_timeout".to_string(),
        serde_bser::value::Value::Integer(60000),
    );
    let query = serde_bser::value::Value::Array(vec![
        bser_byte_string(b"query"),
        bser_byte_string(&root_bytes),
        serde_bser::value::Value::Object(query_fields),
    ]);
    write_v1_request(&mut stream, &query);
    let query_response = decode_bser_v1_response(&read_bser_frame(&mut stream));
    assert!(
        query_response.object_field(b"error").is_none(),
        "query with the byte-string root failed: {query_response:?}"
    );
    let names = file_field_values(&query_response, b"name");
    assert!(
        names.iter().any(
            |name| name.kind == IndependentBserStringKind::Byte && name.bytes == b"tracked.txt"
        ),
        "the watched byte-string root should contain tracked.txt: {query_response:?}"
    );

    drop(stream);
    foreground.shutdown();
}

// A subscription on a non-UTF-8 root must deliver the root and every matching
// file as exact BSER byte strings; a lossy conversion would alias distinct
// names through U+FFFD or fail the response entirely.
#[cfg(unix)]
#[test]
#[cfg_attr(target_os = "macos", ignore = "APFS rejects non-UTF-8 file names")]
fn daemon_subscription_delivers_exact_byte_paths_and_byte_string_root() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let _state = process_state();
    let daemon = Daemon::new();
    let root = daemon.dir.join(OsStr::from_bytes(b"root\xff"));
    watched_dir(&root);
    std::fs::write(root.join(OsStr::from_bytes(b"bad\xff")), b"a").unwrap();
    std::fs::write(root.join(OsStr::from_bytes(b"bad\xfe")), b"b").unwrap();
    std::fs::write(root.join("back\\slash"), b"c").unwrap();
    let foreground = daemon.spawn_foreground();

    let mut stream = connect_unix_stream(&daemon.socket);
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("stream timeout should be configurable");

    let root_bytes = root.as_os_str().as_bytes().to_vec();
    write_v1_request(
        &mut stream,
        &serde_bser::value::Value::Array(vec![
            bser_byte_string(b"watch"),
            bser_byte_string(&root_bytes),
        ]),
    );
    let watch = decode_bser_v1_response(&read_bser_frame(&mut stream));
    assert!(
        watch.object_field(b"error").is_none(),
        "watch failed: {watch:?}"
    );

    let mut query_fields = std::collections::HashMap::new();
    query_fields.insert(
        "fields".to_string(),
        serde_bser::value::Value::Array(vec![bser_byte_string(b"name")]),
    );
    write_v1_request(
        &mut stream,
        &serde_bser::value::Value::Array(vec![
            bser_byte_string(b"subscribe"),
            bser_byte_string(&root_bytes),
            bser_byte_string(b"byte-sub"),
            serde_bser::value::Value::Object(query_fields),
        ]),
    );
    let ack = decode_bser_v1_response(&read_bser_frame(&mut stream));
    assert_eq!(
        ack.object_field(b"subscribe")
            .and_then(IndependentBserValue::as_text),
        Some("byte-sub")
    );
    let unilateral = decode_bser_v1_response(&read_bser_frame(&mut stream));
    assert!(
        unilateral.object_field(b"error").is_none(),
        "subscribe failed: {unilateral:?}"
    );

    let (root_kind, delivered_root) =
        independent_string(unilateral.object_field(b"root").expect("subscription root"));
    assert_eq!(root_kind, IndependentBserStringKind::Byte);
    assert_eq!(delivered_root, root_bytes);

    let mut names: Vec<Vec<u8>> = file_field_values(&unilateral, b"name")
        .iter()
        .map(|name| name.bytes.clone())
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            b".watchmanconfig".to_vec(),
            b"back\\slash".to_vec(),
            b"bad\xfe".to_vec(),
            b"bad\xff".to_vec(),
        ],
        "subscription delivery must keep both invalid names distinct and the literal backslash intact"
    );
    assert!(
        !names
            .iter()
            .any(|name| name.windows(3).any(|window| window == b"\xef\xbf\xbd")),
        "no delivered name may contain U+FFFD: {names:?}"
    );

    drop(stream);
    foreground.shutdown();
}

// A client object shaped like the internal `$bytes` tag must stay an object
// when it is echoed through state metadata, while a genuine BSER byte string
// keeps the byte-string opcode even when its bytes are valid UTF-8.
#[cfg(unix)]
#[test]
fn daemon_preserves_state_metadata_value_distinctions() {
    type BserCase = (
        &'static [u8],
        Option<serde_bser::value::Value>,
        Option<IndependentBserValue>,
    );
    use std::os::unix::ffi::OsStrExt;

    let _state = process_state();
    let daemon = Daemon::new();
    let root = daemon.dir.join("metadata-root");
    watched_dir(&root);
    std::fs::write(root.join("tracked.txt"), b"x").unwrap();
    let foreground = daemon.spawn_foreground();

    let mut stream = connect_unix_stream(&daemon.socket);
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("stream timeout should be configurable");

    let root_bytes = root.as_os_str().as_bytes().to_vec();
    let mut subscribe_options = std::collections::HashMap::new();
    subscribe_options.insert(
        "fields".to_string(),
        serde_bser::value::Value::Array(vec![bser_byte_string(b"name")]),
    );
    subscribe_options.insert(
        "defer".to_string(),
        serde_bser::value::Value::Array(
            [
                "object",
                "byte",
                "missing",
                "null",
                "false",
                "empty-array",
                "empty-object",
                "v2-byte",
                "v2-text",
            ]
            .iter()
            .map(|name| bser_byte_string(name.as_bytes()))
            .collect(),
        ),
    );
    write_v1_request(
        &mut stream,
        &serde_bser::value::Value::Array(vec![
            bser_byte_string(b"watch"),
            bser_byte_string(&root_bytes),
        ]),
    );
    let watch = decode_bser_v1_response(&read_bser_frame(&mut stream));
    assert!(
        watch.object_field(b"error").is_none(),
        "watch failed: {watch:?}"
    );
    write_v1_request(
        &mut stream,
        &serde_bser::value::Value::Array(vec![
            bser_byte_string(b"subscribe"),
            bser_byte_string(&root_bytes),
            bser_byte_string(b"metadata-sub"),
            serde_bser::value::Value::Object(subscribe_options),
        ]),
    );
    let ack = decode_bser_v1_response(&read_bser_frame(&mut stream));
    assert_eq!(
        ack.object_field(b"subscribe")
            .and_then(IndependentBserValue::as_text),
        Some("metadata-sub")
    );
    let initial = decode_bser_v1_response(&read_bser_frame(&mut stream));
    assert!(
        initial.object_field(b"error").is_none(),
        "subscribe failed: {initial:?}"
    );

    let state_request = |stream: &mut UnixStream,
                         v2: bool,
                         command: &[u8],
                         state: &[u8],
                         metadata: Option<serde_bser::value::Value>|
     -> IndependentBserValue {
        let mut options = std::collections::HashMap::new();
        options.insert("name".to_string(), bser_byte_string(state));
        if let Some(metadata) = metadata {
            options.insert("metadata".to_string(), metadata);
        }
        let request = serde_bser::value::Value::Array(vec![
            bser_byte_string(command),
            bser_byte_string(&root_bytes),
            serde_bser::value::Value::Object(options),
        ]);
        if v2 {
            write_v2_request(stream, 0, &request);
        } else {
            write_v1_request(stream, &request);
        }
        read_state_unilateral(stream, command, state)
    };

    let mut object_metadata = std::collections::HashMap::new();
    object_metadata.insert(
        "$bytes".to_string(),
        serde_bser::value::Value::Array(vec![serde_bser::value::Value::Integer(255)]),
    );
    let cases: Vec<BserCase> = vec![
        (
            b"object",
            Some(serde_bser::value::Value::Object(object_metadata)),
            None,
        ),
        (
            b"byte",
            Some(bser_byte_string(&[0xff])),
            Some(IndependentBserValue::String(IndependentBserString {
                kind: IndependentBserStringKind::Byte,
                bytes: vec![0xff],
            })),
        ),
        (b"missing", None, None),
        (
            b"null",
            Some(serde_bser::value::Value::Null),
            Some(IndependentBserValue::Null),
        ),
        (
            b"false",
            Some(serde_bser::value::Value::Bool(false)),
            Some(IndependentBserValue::Bool(false)),
        ),
        (
            b"empty-array",
            Some(serde_bser::value::Value::Array(Vec::new())),
            Some(IndependentBserValue::Array(Vec::new())),
        ),
        (
            b"empty-object",
            Some(serde_bser::value::Value::Object(
                std::collections::HashMap::default(),
            )),
            Some(IndependentBserValue::Object(Vec::new())),
        ),
    ];
    for (state, metadata, expected) in cases {
        let entered = state_request(&mut stream, false, b"state-enter", state, metadata);
        if state == b"object" {
            match entered.object_field(b"metadata") {
                Some(IndependentBserValue::Object(entries)) => {
                    assert_eq!(entries.len(), 1);
                    assert_eq!(entries[0].0.bytes, b"$bytes");
                }
                other => panic!("tag-shaped metadata must stay an object, got {other:?}"),
            }
        } else {
            assert_eq!(
                entered.object_field(b"metadata").cloned(),
                expected,
                "state {state:?}"
            );
        }
        let _ = state_request(&mut stream, false, b"state-leave", state, None);
    }

    // A BSER v2 ByteString stays a byte string even when its bytes are valid
    // UTF-8, and a Utf8String stays UTF-8: re-emission keeps the opcode.
    for (state, metadata, kind) in [
        (
            b"v2-byte".as_slice(),
            serde_bser::value::Value::ByteString(b"hello".to_vec().into()),
            IndependentBserStringKind::Byte,
        ),
        (
            b"v2-text".as_slice(),
            serde_bser::value::Value::Utf8String("hello".to_string()),
            IndependentBserStringKind::Utf8,
        ),
    ] {
        let entered = state_request(&mut stream, true, b"state-enter", state, Some(metadata));
        assert_eq!(
            entered.object_field(b"metadata").cloned(),
            Some(IndependentBserValue::String(IndependentBserString {
                kind,
                bytes: b"hello".to_vec(),
            })),
            "state {state:?}"
        );
        let _ = state_request(&mut stream, true, b"state-leave", state, None);
    }

    drop(stream);
    foreground.shutdown();
}

// JSON has no native byte-string primitive, but its wire responses must still
// keep an explicit byte-string tag distinct from text, and keep missing, null,
// false, empty, and error envelopes distinct.
#[cfg(unix)]
#[test]
fn daemon_preserves_json_value_distinctions() {
    let _state = process_state();
    let daemon = Daemon::new();
    let root = daemon.dir.join("json-distinctions-root");
    watched_dir(&root);
    std::fs::write(root.join("text.txt"), b"x").unwrap();
    if common::NON_UTF8_NAMES {
        use std::os::unix::ffi::OsStrExt;
        std::fs::write(root.join(std::ffi::OsStr::from_bytes(b"bad\xff")), b"y").unwrap();
    }
    let foreground = daemon.spawn_foreground();

    let mut stream = connect_unix_stream(&daemon.socket);
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("stream timeout should be configurable");

    write_json_stream_request(&mut stream, &json!(["watch", root]));
    let _ = read_json_until(&mut stream, |response| response.get("watch").is_some());

    write_json_stream_request(
        &mut stream,
        &json!([
            "query",
            root,
            {"fields": ["name"], "expression": ["match", "*"], "sync_timeout": 60000}
        ]),
    );
    let query = read_json_until(&mut stream, |response| response.get("files").is_some());
    let names = query["files"].as_array().cloned().unwrap_or_default();
    assert!(
        names.contains(&json!("text.txt")),
        "text name missing: {names:?}"
    );
    if common::NON_UTF8_NAMES {
        assert!(
            names.contains(&json!({"$bytes": [98, 97, 100, 255]})),
            "byte name missing: {names:?}"
        );
    }

    write_json_stream_request(
        &mut stream,
        &json!([
            "query",
            root,
            {"fields": ["name"], "expression": ["match", "no-such-name*"], "sync_timeout": 60000}
        ]),
    );
    let empty = read_json_until(&mut stream, |response| response.get("files").is_some());
    assert_eq!(empty["files"], json!([]));
    assert!(empty.get("error").is_none());

    write_json_stream_request(&mut stream, &json!(["bogus-command"]));
    let error = read_json_until(&mut stream, |response| response.get("error").is_some());
    assert!(
        error.get("files").is_none(),
        "an error envelope must not carry files: {error:?}"
    );

    write_json_stream_request(
        &mut stream,
        &json!([
            "subscribe",
            root,
            "json-sub",
            {"fields": ["name"], "defer": ["object", "missing", "null", "false", "empty"]}
        ]),
    );
    let _ = read_json_until(&mut stream, |response| response.get("subscribe").is_some());
    let _ = read_json_until(&mut stream, |response| response.get("files").is_some());

    let state_event = |stream: &mut UnixStream,
                       command: &str,
                       state: &str,
                       metadata: Option<serde_json::Value>| {
        let mut options = serde_json::Map::new();
        options.insert("name".to_string(), json!(state));
        if let Some(metadata) = metadata {
            options.insert("metadata".to_string(), metadata);
        }
        write_json_stream_request(stream, &json!([command, root, options]));
        read_json_until(stream, |response| {
            response["unilateral"] == json!(true)
                && response.get(command).and_then(serde_json::Value::as_str) == Some(state)
        })
    };

    let cases = [
        (
            "object",
            Some(json!({"$bytes": [255]})),
            Some(json!({"$bytes": [255]})),
        ),
        ("missing", None, None),
        ("null", Some(json!(null)), Some(json!(null))),
        ("false", Some(json!(false)), Some(json!(false))),
        ("empty", Some(json!([])), Some(json!([]))),
    ];
    for (state, metadata, expected) in cases {
        let event = state_event(&mut stream, "state-enter", state, metadata);
        assert_eq!(event.get("metadata").cloned(), expected, "state {state}");
        let _ = state_event(&mut stream, "state-leave", state, None);
    }

    drop(stream);
    foreground.shutdown();
}

// The Rust client decodes the daemon's state metadata without going through
// the daemon-internal JSON flow, so it must observe text and byte strings as
// different value variants and keep a missing metadata field distinct.
#[cfg(unix)]
#[test]
fn independent_client_preserves_value_distinctions() {
    async fn read_state_metadata(
        subscription: &mut watchman::Subscription<NameOnly>,
        state_name: &str,
        entering: bool,
    ) -> Option<watchman::Value> {
        loop {
            let event = tokio::time::timeout(Duration::from_secs(3), subscription.next())
                .await
                .expect("state event should arrive")
                .expect("subscription event should decode");
            match event {
                SubscriptionData::StateEnter {
                    state_name: name,
                    metadata,
                } if entering && name == state_name => return metadata,
                SubscriptionData::StateLeave {
                    state_name: name,
                    metadata,
                } if !entering && name == state_name => return metadata,
                _ => {}
            }
        }
    }

    let _state = process_state();
    let daemon = Daemon::new();
    let root = daemon.dir.join("independent-distinctions-root");
    watched_dir(&root);
    std::fs::write(root.join("tracked.txt"), b"z").unwrap();
    let foreground = daemon.spawn_foreground();

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime should build")
        .block_on(async {
            let client = Connector::new()
                .unix_domain_socket(&daemon.socket)
                .connect()
                .await
                .unwrap();
            let resolved = client
                .resolve_root(CanonicalPath::canonicalize(&root).unwrap())
                .await
                .unwrap();

            let (mut subscription, _) = client
                .subscribe::<NameOnly>(
                    &resolved,
                    SubscribeRequest {
                        fields: vec!["name"],
                        defer: vec!["byte", "text", "missing"],
                        ..Default::default()
                    },
                )
                .await
                .unwrap();

            let cases: Vec<(&str, Option<watchman::Value>)> = vec![
                (
                    "byte",
                    Some(watchman::Value::ByteString(b"raw\xff".to_vec().into())),
                ),
                (
                    "text",
                    Some(watchman::Value::Utf8String("hello".to_string())),
                ),
                ("missing", None),
            ];
            for (state, metadata) in cases {
                client
                    .state_enter(&resolved, state, SyncTimeout::Default, metadata.clone())
                    .await
                    .unwrap();
                assert_eq!(
                    read_state_metadata(&mut subscription, state, true).await,
                    metadata,
                    "state {state}"
                );
                client
                    .state_leave(&resolved, state, SyncTimeout::Default, None)
                    .await
                    .unwrap();
                let _ = read_state_metadata(&mut subscription, state, false).await;
            }

            subscription.cancel().await.unwrap();
            drop(client);
        });
    foreground.shutdown();
}

#[cfg(unix)]
#[test]
fn foreground_daemon_subscription_recovery_converges_client_tree() {
    let _state = process_state();
    let daemon = Daemon::new();
    let root = daemon.dir.join("recovery-root");
    watched_dir(&root);
    std::fs::write(root.join("before.txt"), b"before").unwrap();
    let foreground = daemon.spawn_foreground();

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("subscription recovery runtime should build")
        .block_on(async {
            let client = Connector::new()
                .unix_domain_socket(&daemon.socket)
                .connect()
                .await
                .unwrap();
            let resolved = client
                .resolve_root(CanonicalPath::canonicalize(&root).unwrap())
                .await
                .unwrap();
            let invalid = client
                .subscribe::<InvalidSubscriptionFields>(&resolved, SubscribeRequest::default())
                .await;
            assert!(
                invalid.is_err(),
                "an invalid public subscription should fail before acknowledgement"
            );
            let (mut subscription, _) = client
                .subscribe::<NameAndExists>(&resolved, SubscribeRequest::default())
                .await
                .unwrap();

            let initial = tokio::time::timeout(Duration::from_secs(3), subscription.next())
                .await
                .expect("initial subscription batch should arrive")
                .unwrap();
            let mut client_tree = BTreeSet::new();
            match initial {
                SubscriptionData::FilesChanged(result) => {
                    assert!(apply_subscription_batch(&mut client_tree, result));
                }
                other => panic!("expected initial files batch, got {other:?}"),
            }
            assert_eq!(
                client_tree,
                [
                    std::path::PathBuf::from(".watchmanconfig"),
                    std::path::PathBuf::from("before.txt"),
                ]
                .into_iter()
                .collect()
            );

            std::fs::remove_file(root.join("before.txt")).unwrap();
            std::fs::write(root.join("after.txt"), b"after").unwrap();
            std::fs::write(root.join("wake.txt"), b"wake").unwrap();
            client
                .generic_request::<_, serde_json::Value>(("debug-recrawl", root.clone()))
                .await
                .unwrap();

            let mut fresh = false;
            for _ in 0..8 {
                let event = tokio::time::timeout(Duration::from_secs(3), subscription.next())
                    .await
                    .expect("subscription recovery batch should arrive")
                    .unwrap();
                match event {
                    SubscriptionData::FilesChanged(result) => {
                        fresh = apply_subscription_batch(&mut client_tree, result);
                        if fresh {
                            break;
                        }
                    }
                    other => panic!("expected files batch during recovery, got {other:?}"),
                }
            }
            assert!(fresh, "recrawl should produce a fresh subscription batch");
            assert_eq!(
                client_tree,
                [
                    std::path::PathBuf::from(".watchmanconfig"),
                    std::path::PathBuf::from("after.txt"),
                    std::path::PathBuf::from("wake.txt"),
                ]
                .into_iter()
                .collect()
            );

            subscription.cancel().await.unwrap();
            drop(client);
        });
    foreground.shutdown();
}

#[cfg(unix)]
fn apply_subscription_batch(
    client_tree: &mut BTreeSet<std::path::PathBuf>,
    result: watchman::pdu::QueryResult<NameAndExists>,
) -> bool {
    let is_fresh = result.is_fresh_instance;
    if is_fresh {
        client_tree.clear();
    }
    for file in result.files.unwrap_or_default() {
        let exists = *file.exists;
        let path = file.name.into_inner();
        if exists {
            client_tree.insert(path);
        } else {
            client_tree.remove(&path);
        }
    }
    is_fresh
}

#[cfg(unix)]
#[test]
fn oversized_daemon_peer_is_rejected_without_affecting_valid_peer() {
    let _state = process_state();
    let daemon = Daemon::new();
    let foreground = daemon.spawn_foreground();

    let mut oversized = connect_unix_stream(&daemon.socket);
    oversized
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("stream timeout should be configurable");
    let mut frame = vec![0, 2, 0, 0, 0, 0, 0x05];
    frame.extend_from_slice(
        &i32::try_from(serde_bser::frame::MAX_FRAME_BYTES)
            .unwrap()
            .to_le_bytes(),
    );
    oversized
        .write_all(&frame)
        .expect("oversized declaration write should succeed");

    let mut probe = [0; 1];
    let oversized_deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        match oversized.read(&mut probe) {
            Ok(0) => break,
            Ok(_) => panic!("oversized peer should not receive a response"),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) && std::time::Instant::now() < oversized_deadline => {}
            Err(error) => panic!("oversized peer should be closed: {error}"),
        }
    }

    let response = send_json_request(&daemon.socket, &json!(["get-pid"]));
    assert!(response["pid"].as_u64().is_some());

    foreground.shutdown();
}

#[cfg(unix)]
fn run_inetd_startup(socket: &Path, config: &Path, socket_mode: u32) -> std::process::Output {
    run_inetd_startup_with_path(socket, socket, config, socket_mode)
}

#[cfg(unix)]
fn run_inetd_startup_with_path(
    bound_socket: &Path,
    configured_socket: &Path,
    config: &Path,
    socket_mode: u32,
) -> std::process::Output {
    let listener = UnixListener::bind(bound_socket).unwrap();
    // Linux validates permissions from the descriptor, while Darwin rejects
    // fchmod on socket descriptors and validates the pathname entry instead.
    std::fs::set_permissions(bound_socket, std::fs::Permissions::from_mode(socket_mode)).unwrap();
    #[cfg(not(target_os = "macos"))]
    assert_eq!(
        unsafe { libc::fchmod(listener.as_raw_fd(), socket_mode) },
        0,
        "inetd listener descriptor permissions should match its pathname"
    );
    let stdin_fd = unsafe { libc::dup(listener.as_raw_fd()) };
    assert!(stdin_fd >= 0, "dup should succeed for inetd listener");
    let stdin_file = unsafe { std::fs::File::from_raw_fd(stdin_fd) };

    let output = watchman_command()
        .args(["--foreground", "--inetd", "--unix-listener-path"])
        .arg(configured_socket)
        .env("WATCHMAN_CONFIG_FILE", config)
        .env("WATCHMAN_RUST_EXIT_AFTER_BIND", "1")
        .stdin(Stdio::from(stdin_file))
        .output()
        .expect("watchman inetd daemon should launch");
    drop(listener);
    output
}

#[cfg(unix)]
fn wait_for_log_entry(path: &Path, needle: &str) -> String {
    let mut contents = String::new();
    wait_until(
        &format!("log entry {needle:?} in {}", path.display()),
        || {
            contents = std::fs::read_to_string(path).unwrap_or_default();
            contents.contains(needle)
        },
    );
    contents
}

#[cfg(unix)]
fn send_json_request(path: &Path, request: &serde_json::Value) -> serde_json::Value {
    send_json_request_timeout(path, request, Duration::from_secs(15))
}

#[cfg(unix)]
fn send_json_request_timeout(
    path: &Path,
    request: &serde_json::Value,
    timeout: Duration,
) -> serde_json::Value {
    let mut stream = connect_unix_stream(path);
    stream.set_read_timeout(Some(timeout)).unwrap();
    write_json_stream_request(&mut stream, request);
    read_json_stream_response_timeout(&mut stream, timeout)
}

#[cfg(unix)]
fn write_json_stream_request(stream: &mut UnixStream, request: &serde_json::Value) {
    let mut payload = serde_json::to_vec(request).expect("request should serialize");
    payload.push(b'\n');
    stream
        .write_all(&payload)
        .expect("JSON request write should succeed");
}

#[cfg(unix)]
fn read_json_stream_response(stream: &mut UnixStream) -> serde_json::Value {
    read_json_stream_response_timeout(stream, Duration::from_secs(15))
}

/// Reads one newline-terminated JSON response a byte at a time so a following
/// response stays in the socket for the next call.
#[cfg(unix)]
fn read_json_stream_response_timeout(
    stream: &mut UnixStream,
    timeout: Duration,
) -> serde_json::Value {
    let deadline = std::time::Instant::now() + timeout;
    let mut response = Vec::new();
    loop {
        let mut byte = [0_u8; 1];
        match read_until_deadline(stream, &mut byte, deadline) {
            Ok(1) => {
                response.push(byte[0]);
                if byte[0] == b'\n' {
                    return serde_json::from_slice(&response)
                        .expect("response should be valid JSON");
                }
            }
            Ok(_) => panic!("daemon closed connection mid-response"),
            Err(error) => panic!("JSON response was not received within {timeout:?}: {error}"),
        }
    }
}

/// Reads into `buf`, retrying read-timeout wakeups until `deadline`.
#[cfg(unix)]
fn read_until_deadline(
    stream: &mut UnixStream,
    buf: &mut [u8],
    deadline: std::time::Instant,
) -> std::io::Result<usize> {
    loop {
        match stream.read(buf) {
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) && std::time::Instant::now() < deadline => {}
            result => return result,
        }
    }
}

#[cfg(unix)]
fn read_json_until(
    stream: &mut UnixStream,
    predicate: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    for _ in 0..16 {
        let response = read_json_stream_response(stream);
        if predicate(&response) {
            return response;
        }
    }
    panic!("timed out waiting for a JSON response matching the predicate");
}

#[cfg(unix)]
fn encode_bser_v1(value: &impl serde::Serialize) -> Vec<u8> {
    serde_bser::serialize_v1(Vec::new(), value).unwrap()
}

#[cfg(unix)]
fn write_v2_request(stream: &mut UnixStream, capabilities: u32, value: &impl serde::Serialize) {
    let payload = serde_bser::serialize_with_options(
        Vec::new(),
        value,
        serde_bser::SerializerOptions::v2(capabilities),
    )
    .unwrap();
    stream
        .write_all(&payload)
        .expect("BSER v2 request write should succeed");
}

#[cfg(unix)]
fn read_bser_frame(stream: &mut UnixStream) -> Vec<u8> {
    read_bser_frame_with_timeout(stream, Duration::from_secs(15))
}

/// Reads one BSER frame: byte by byte until the header gives the frame length,
/// then the remainder.
#[cfg(unix)]
fn read_bser_frame_with_timeout(stream: &mut UnixStream, timeout: Duration) -> Vec<u8> {
    let deadline = std::time::Instant::now() + timeout;
    let mut frame = Vec::new();
    loop {
        let mut byte = [0; 1];
        let read = read_until_deadline(stream, &mut byte, deadline)
            .unwrap_or_else(|error| panic!("frame read should succeed: {error}"));
        assert!(read > 0, "daemon closed connection mid-frame");
        frame.push(byte[0]);
        let Some(expected_len) = serde_bser::frame::parse_frame_length(&frame)
            .unwrap_or_else(|error| panic!("unexpected BSER frame: {error}"))
        else {
            continue;
        };
        while frame.len() < expected_len {
            let mut chunk = vec![0; expected_len - frame.len()];
            let read = read_until_deadline(stream, &mut chunk, deadline)
                .unwrap_or_else(|error| panic!("frame read should succeed: {error}"));
            assert!(
                read > 0,
                "daemon closed connection before full frame arrived"
            );
            frame.extend_from_slice(&chunk[..read]);
        }
        return frame;
    }
}

#[cfg(unix)]
fn decode_bser_v1_response(frame: &[u8]) -> IndependentBserValue {
    let (version, capabilities, value) = decode_independent_bser_frame(frame).unwrap();
    assert_eq!(version, 1);
    assert_eq!(capabilities, 0);
    value
}

#[cfg(unix)]
fn assert_independent_sockname_response(frame: &[u8], socket: &Path) {
    let (version, capabilities, response) = decode_independent_bser_frame(frame).unwrap();
    assert_eq!(version, 2);
    assert_eq!(capabilities, 0);
    let expected = socket.display().to_string();
    assert_eq!(
        response
            .object_field(b"sockname")
            .and_then(IndependentBserValue::as_text),
        Some(expected.as_str())
    );
    assert_eq!(
        response
            .object_field(b"sockname")
            .and_then(IndependentBserValue::string)
            .map(|value| value.kind),
        Some(IndependentBserStringKind::Byte),
        "CLI BSER output must retain Watchman's byte-string sockname field"
    );
    assert!(
        response.object_field(b"unix_domain").is_none(),
        "CLI BSER output must omit the upstream-incompatible unix_domain field"
    );
}
