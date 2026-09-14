/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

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
use std::path::PathBuf;
#[cfg(any(unix, windows))]
use std::process::Command;
#[cfg(unix)]
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
#[cfg(unix)]
use std::time::Duration;

pub mod common;

use watchman::args::Args;
use watchman::daemon::{run_foreground, spawn_background};
#[cfg(unix)]
use watchman::pdu::SubscribeRequest;
use watchman::process_lock::{ProcessLock, read_pidfile};
use watchman::signals;
#[cfg(unix)]
use watchman::socket_perms::ensure_runtime_directory;
#[cfg(unix)]
use watchman::{CanonicalPath, Connector, SubscriptionData};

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

fn unique_path(name: &str) -> PathBuf {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    static RUNTIME_DIR: OnceLock<PathBuf> = OnceLock::new();
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let base = RUNTIME_DIR.get_or_init(|| {
        let base = std::env::temp_dir().join(format!("watchman-tests-{}", std::process::id()));
        #[cfg(unix)]
        ensure_runtime_directory(&base, Uid::effective()).unwrap();
        #[cfg(not(unix))]
        std::fs::create_dir_all(&base).unwrap();
        base
    });
    base.join(format!("watchman-{name}-{}-{id}", std::process::id()))
}

fn lifecycle_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|err| err.into_inner())
}

#[test]
fn second_lock_attempt_fails() {
    let path = unique_path("lock");
    let _first = ProcessLock::try_acquire(&path).expect("first lock should succeed");
    let second = ProcessLock::try_acquire(&path);
    assert!(second.is_err(), "second lock attempt should fail");
}

#[test]
fn pidfile_contains_active_pid() {
    let path = unique_path("pid");
    let lock = ProcessLock::try_acquire(&path).expect("lock should succeed");
    lock.write_pid().expect("pid write should succeed");
    let pid = read_pidfile(&path).expect("pidfile should be readable");
    assert_eq!(pid.trim(), std::process::id().to_string());
}

#[test]
fn lifecycle_entrypoints_exist() {
    let _foreground: fn(Args) -> anyhow::Result<()> = run_foreground;
    let _background: fn(Args) -> anyhow::Result<()> = spawn_background;
}

#[test]
fn foreground_mode_writes_pid() {
    let _guard = lifecycle_test_lock();
    let socket = unique_path("foreground.sock");
    let pidfile = unique_path("foreground.pid");
    let args = Args {
        foreground: true,
        inetd: false,
        no_site_spawner: false,
        unix_listener_path: socket.clone(),
        named_pipe_path: None,
        logfile: None,
        log_level: None,
        verbose: false,
        statefile: None,
        no_save_state: false,
        pidfile: Some(pidfile.clone()),
    };

    std::env::set_var("WATCHMAN_RUST_EXIT_AFTER_BIND", "1");
    run_foreground(args).expect("foreground run should initialize and write pid");
    std::env::remove_var("WATCHMAN_RUST_EXIT_AFTER_BIND");

    let pid = read_pidfile(&pidfile).expect("pidfile should be readable");
    assert_eq!(pid.trim(), std::process::id().to_string());
}

#[cfg(unix)]
#[test]
fn foreground_startup_continues_after_corrupt_statefile() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let socket = unique_path("corrupt-state.sock");
    let pidfile = unique_path("corrupt-state.pid");
    let statefile = unique_path("corrupt-state.state");
    std::fs::write(&statefile, b"{not-json\n").unwrap();
    let _bind_exit_guard = EnvVarGuard::set("WATCHMAN_RUST_EXIT_AFTER_BIND", "1");

    let mut args = socket_args(socket.clone(), pidfile.clone());
    args.statefile = Some(statefile.clone());
    run_foreground(args).expect("corrupt optional state should not prevent startup");

    assert!(socket.exists(), "startup should bind before exiting");
    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_file(&pidfile);
    let _ = std::fs::remove_file(&statefile);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn foreground_startup_rejects_socket_directory_not_owned_by_user() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let pidfile = unique_path("root-owned-dir.pid");
    let config = unique_path("root-owned-dir.json");
    std::fs::write(&config, b"{}\n").unwrap();
    let _config_guard = EnvVarGuard::set("WATCHMAN_CONFIG_FILE", &config);

    let socket = std::path::PathBuf::from(format!(
        "/usr/watchman-{}-{}.sock",
        std::process::id(),
        unique_path("root-owned-dir-socket")
            .file_name()
            .unwrap()
            .to_string_lossy()
    ));
    let args = Args {
        foreground: true,
        inetd: false,
        no_site_spawner: false,
        unix_listener_path: socket.clone(),
        named_pipe_path: None,
        logfile: None,
        log_level: None,
        verbose: false,
        statefile: None,
        no_save_state: false,
        pidfile: Some(pidfile.clone()),
    };

    let err = run_foreground(args).expect_err("startup should reject root-owned socket directory");
    let message = format!("{err:#}");
    assert!(message.contains("refusing to use socket directory /usr"));
    assert!(
        message.contains("doesn't match your euid"),
        "unexpected error: {message}"
    );

    let _ = std::fs::remove_file(&pidfile);
    let _ = std::fs::remove_file(&config);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn foreground_startup_rejects_group_or_world_writable_socket_directory() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let runtime_dir = unique_path("writable-runtime");
    std::fs::create_dir_all(&runtime_dir).unwrap();
    std::fs::set_permissions(&runtime_dir, std::fs::Permissions::from_mode(0o777)).unwrap();

    let socket = runtime_dir.join("watchman.sock");
    let pidfile = unique_path("writable-runtime.pid");
    let config = unique_path("writable-runtime.json");
    std::fs::write(&config, b"{}\n").unwrap();
    let _config_guard = EnvVarGuard::set("WATCHMAN_CONFIG_FILE", &config);

    let args = Args {
        foreground: true,
        inetd: false,
        no_site_spawner: false,
        unix_listener_path: socket.clone(),
        named_pipe_path: None,
        logfile: None,
        log_level: None,
        verbose: false,
        statefile: None,
        no_save_state: false,
        pidfile: Some(pidfile.clone()),
    };

    let err = run_foreground(args)
        .expect_err("startup should reject group/world writable socket directory");
    let message = format!("{err:#}");
    assert!(message.contains("refusing to use socket directory"));
    assert!(
        message.contains("allow group or others to write to it"),
        "unexpected error: {message}"
    );

    let _ = std::fs::remove_file(&pidfile);
    let _ = std::fs::remove_file(&config);
    std::fs::set_permissions(&runtime_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let _ = std::fs::remove_dir_all(&runtime_dir);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn foreground_startup_accepts_symlinked_watchman_runtime_directory() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let target_dir = secure_runtime_dir("symlink-runtime-target");
    let symlink_dir = unique_path("symlink-runtime-link");
    std::os::unix::fs::symlink(&target_dir, &symlink_dir).unwrap();

    let socket = symlink_dir.join("watchman.sock");
    let pidfile = unique_path("symlink-runtime.pid");
    let _bind_exit_guard = EnvVarGuard::set("WATCHMAN_RUST_EXIT_AFTER_BIND", "1");

    run_foreground(socket_args(socket.clone(), pidfile.clone()))
        .expect("startup should follow symlinked watchman-managed runtime directories safely");

    let target_metadata = std::fs::metadata(&target_dir).unwrap();
    let socket_metadata = std::fs::metadata(&socket).unwrap();
    assert_eq!(target_metadata.mode() & 0o7777, 0o2700);
    assert_eq!(socket_metadata.mode() & 0o777, 0o600);

    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_file(&pidfile);
    let _ = std::fs::remove_file(&symlink_dir);
    cleanup_runtime_dir(&target_dir);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn discovery_reader_rejects_symlinked_discovery_file() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();

    let runtime_base = secure_runtime_dir("discovery-symlink-runtime");
    let _runtime_guard = EnvVarGuard::set("XDG_RUNTIME_DIR", &runtime_base);
    let runtime_dir = runtime_base.join("watchman");
    ensure_runtime_directory(&runtime_dir, Uid::effective()).unwrap();

    let discovery_path = watchman::daemon::discovery_file_path();
    let target = unique_path("discovery-symlink-target");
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

    let _ = std::fs::remove_file(&discovery_path);
    let _ = std::fs::remove_file(&target);
    cleanup_runtime_dir(&runtime_dir);
    let _ = std::fs::remove_dir_all(&runtime_base);
}

#[cfg(unix)]
#[test]
fn foreground_startup_uses_default_socket_permissions() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let runtime_dir = secure_runtime_dir("sock-default-runtime");
    let socket = runtime_dir.join("watchman.sock");
    let pidfile = unique_path("sock-default.pid");
    let _bind_exit_guard = EnvVarGuard::set("WATCHMAN_RUST_EXIT_AFTER_BIND", "1");

    run_foreground(socket_args(socket.clone(), pidfile.clone()))
        .expect("startup should use owner-only default socket permissions");

    let directory = std::fs::metadata(&runtime_dir).expect("socket directory should exist");
    let socket_metadata =
        std::fs::metadata(&socket).expect("socket should exist after bind exit hook");
    assert_eq!(directory.mode() & 0o7777, 0o2700);
    assert_eq!(socket_metadata.mode() & 0o777, 0o600);

    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_file(&pidfile);
    cleanup_runtime_dir(&runtime_dir);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn foreground_startup_rejects_existing_unmanaged_socket_directory() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let runtime_dir = unique_path("unmanaged-runtime");
    std::fs::create_dir_all(&runtime_dir).unwrap();
    std::fs::set_permissions(&runtime_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    let socket = runtime_dir.join("watchman.sock");
    let pidfile = unique_path("unmanaged-runtime.pid");

    let err = run_foreground(socket_args(socket, pidfile.clone()))
        .expect_err("startup should refuse to mutate pre-existing unmanaged socket directories");
    let message = format!("{err:#}");
    assert!(message.contains("refusing to use socket directory"));
    assert!(message.contains("not a watchman-managed runtime directory"));

    let _ = std::fs::remove_file(&pidfile);
    let _ = std::fs::remove_dir_all(&runtime_dir);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn default_startup_rejects_group_or_world_writable_runtime_directory() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let runtime_base = unique_path("insecure-default-runtime-base");
    std::fs::create_dir_all(&runtime_base).unwrap();
    let runtime_dir = runtime_base.join("watchman");
    ensure_runtime_directory(&runtime_dir, Uid::effective()).unwrap();
    std::fs::set_permissions(&runtime_dir, std::fs::Permissions::from_mode(0o777)).unwrap();

    let _runtime_guard = EnvVarGuard::set("XDG_RUNTIME_DIR", &runtime_base);
    let config = unique_path("insecure-default-runtime.json");
    std::fs::write(&config, b"{}\n").unwrap();
    let _config_guard = EnvVarGuard::set("WATCHMAN_CONFIG_FILE", &config);
    let err = run_foreground(socket_args(
        watchman::daemon::default_socket_path(),
        unique_path("insecure-default-runtime.pid"),
    ))
    .expect_err("default startup should reject an insecure runtime directory");

    let message = format!("{err:#}");
    assert!(message.contains("refusing to use socket directory"));
    assert!(message.contains("allow group or others to write to it"));

    std::fs::set_permissions(&runtime_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let _ = std::fs::remove_dir_all(&runtime_base);
    let _ = std::fs::remove_file(&config);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn explicit_startup_rejects_an_insecure_existing_socket() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let runtime_dir = secure_runtime_dir("insecure-existing-socket-runtime");
    let socket = runtime_dir.join("watchman.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o666)).unwrap();
    drop(listener);

    let config = unique_path("insecure-existing-socket.json");
    std::fs::write(&config, b"{}\n").unwrap();
    let _config_guard = EnvVarGuard::set("WATCHMAN_CONFIG_FILE", &config);
    let err = run_foreground(socket_args(
        socket.clone(),
        unique_path("insecure-existing-socket.pid"),
    ))
    .expect_err("explicit startup should reject an insecure existing socket");

    let message = format!("{err:#}");
    assert!(message.contains("refusing to replace insecure socket"));
    assert!(message.contains("allow group or others to write to it"));
    assert!(socket.exists(), "rejected sockets must not be removed");

    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_file(&config);
    cleanup_runtime_dir(&runtime_dir);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn inherited_startup_rejects_insecure_socket_and_directory() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let config = unique_path("insecure-inherited.json");
    std::fs::write(&config, b"{}\n").unwrap();

    let socket_runtime = secure_runtime_dir("insecure-inherited-socket-runtime");
    let socket = socket_runtime.join("watchman.sock");

    let output = run_inetd_startup(&socket, &config, 0o666);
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
    let _ = std::fs::remove_file(&socket);
    cleanup_runtime_dir(&socket_runtime);

    let directory_runtime = secure_runtime_dir("insecure-inherited-directory-runtime");
    let directory_socket = directory_runtime.join("watchman.sock");
    std::fs::set_permissions(&directory_runtime, std::fs::Permissions::from_mode(0o777)).unwrap();

    let output = run_inetd_startup(&directory_socket, &config, 0o600);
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

    std::fs::set_permissions(&directory_runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
    let _ = std::fs::remove_file(&directory_socket);
    cleanup_runtime_dir(&directory_runtime);
    let _ = std::fs::remove_file(&config);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn inherited_startup_rejects_socket_path_mismatch() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let config = unique_path("inherited-mismatch.json");
    std::fs::write(&config, b"{}\n").unwrap();
    let runtime_dir = secure_runtime_dir("inherited-mismatch-runtime");
    let bound_socket = runtime_dir.join("socket-a");
    let configured_socket = runtime_dir.join("socket-b");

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

    let _ = std::fs::remove_file(&bound_socket);
    let _ = std::fs::remove_file(&configured_socket);
    cleanup_runtime_dir(&runtime_dir);
    let _ = std::fs::remove_file(&config);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn startup_rejects_non_owner_socket_access_configuration() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let cases = [
        (
            "sock-access-group.json",
            b"{\"sock_access\":{\"group\":true}}\n" as &[u8],
            "sock_access.group requests group access",
        ),
        (
            "sock-access-others.json",
            b"{\"sock_access\":{\"others\":true}}\n",
            "sock_access.others requests other access",
        ),
        (
            "sock-group.json",
            b"{\"sock_group\":\"root\"}\n",
            "sock_group requests group access",
        ),
        (
            "secondary-sock-group.json",
            b"{\"secondary_sock_group\":\"root\"}\n",
            "secondary_sock_group requests secondary-group access",
        ),
    ];

    for (name, contents, expected) in cases {
        let config = unique_path(name);
        std::fs::write(&config, contents).unwrap();
        let _config_guard = EnvVarGuard::set("WATCHMAN_CONFIG_FILE", &config);
        let err = run_foreground(socket_args(
            unique_path("insecure-config.sock"),
            unique_path("insecure-config.pid"),
        ))
        .expect_err("non-owner socket access configuration must fail startup");

        let message = format!("{err:#}");
        assert!(message.contains(expected), "unexpected error: {message}");
        let _ = std::fs::remove_file(&config);
    }

    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn foreground_startup_does_not_autowire_cpp_delegate() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    let runtime_dir = secure_runtime_dir("delegate-disabled-runtime");
    let socket = runtime_dir.join("watchman.sock");
    let pidfile = unique_path("delegate-disabled.pid");
    let delegate_socket = socket.with_file_name(format!(
        "{}.cpp",
        socket.file_name().unwrap().to_string_lossy()
    ));
    let args = Args {
        foreground: true,
        inetd: false,
        no_site_spawner: false,
        unix_listener_path: socket.clone(),
        named_pipe_path: None,
        logfile: None,
        log_level: None,
        verbose: false,
        statefile: None,
        no_save_state: false,
        pidfile: Some(pidfile.clone()),
    };

    std::env::set_var("WATCHMAN_RUST_EXIT_AFTER_BIND", "1");
    run_foreground(args).expect("foreground run should initialize without delegate sidecar");
    std::env::remove_var("WATCHMAN_RUST_EXIT_AFTER_BIND");

    assert!(
        !delegate_socket.exists(),
        "daemon startup should not create a delegated C++ socket"
    );

    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_file(&pidfile);
    cleanup_runtime_dir(&runtime_dir);
}

#[test]
fn background_spawn_refuses_second_instance() {
    let socket = unique_path("background.sock");
    let pidfile = unique_path("background.pid");
    let _first = ProcessLock::try_acquire(&pidfile).expect("first lock should succeed");
    let args = Args {
        foreground: false,
        inetd: false,
        no_site_spawner: false,
        unix_listener_path: socket,
        named_pipe_path: None,
        logfile: None,
        log_level: None,
        verbose: false,
        statefile: None,
        no_save_state: false,
        pidfile: Some(pidfile),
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
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let runtime_dir = secure_runtime_dir("inetd-runtime");
    let previous_runtime_dir = std::env::var_os("XDG_RUNTIME_DIR");
    std::env::set_var("XDG_RUNTIME_DIR", &runtime_dir);

    let socket = unique_path("inetd.sock");
    let pidfile = unique_path("inetd.pid");
    let logfile = unique_path("inetd.log");
    let statefile = unique_path("inetd.state");
    let discovery = watchman::daemon::discovery_file_path();

    let listener = UnixListener::bind(&socket).expect("inetd listener should bind");
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))
        .expect("inetd listener should be owner-only");
    assert_eq!(unsafe { libc::fchmod(listener.as_raw_fd(), 0o600) }, 0);
    let stdin_fd = unsafe { libc::dup(listener.as_raw_fd()) };
    assert!(stdin_fd >= 0, "dup should succeed for inetd listener");
    let stdin_file = unsafe { std::fs::File::from_raw_fd(stdin_fd) };

    let mut child = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .args([
            "--foreground",
            "--inetd",
            "--unix-listener-path",
            socket.to_str().unwrap(),
            "--pidfile",
            pidfile.to_str().unwrap(),
            "--logfile",
            logfile.to_str().unwrap(),
            "--statefile",
            statefile.to_str().unwrap(),
        ])
        .stdin(Stdio::from(stdin_file))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("watchman inetd daemon should launch");

    wait_for_file(&pidfile);
    wait_for_file(&discovery);

    let mut stream = UnixStream::connect(&socket).expect("should connect to inetd daemon socket");
    stream
        .write_all(b"[\"get-sockname\"]\n")
        .expect("get-sockname write should succeed");
    let mut response = vec![0_u8; 4096];
    let n = stream
        .read(&mut response)
        .expect("get-sockname read should succeed");
    let text = String::from_utf8_lossy(&response[..n]);
    assert!(
        text.contains(&format!("\"sockname\":\"{}\"", socket.display())),
        "unexpected get-sockname response: {text}"
    );

    send_shutdown_server(&socket);
    let status = child.wait().expect("inetd daemon should exit");
    assert!(status.success(), "inetd daemon should exit cleanly");

    assert!(
        socket.exists(),
        "inetd mode should not unlink the supervisor-owned socket path"
    );
    wait_for_absence(&discovery);
    wait_for_absence(&pidfile);

    drop(listener);
    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_file(&logfile);
    let _ = std::fs::remove_file(&statefile);
    let _ = std::fs::remove_dir_all(&runtime_dir);
    if let Some(value) = previous_runtime_dir {
        std::env::set_var("XDG_RUNTIME_DIR", value);
    } else {
        std::env::remove_var("XDG_RUNTIME_DIR");
    }
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn binary_can_daemonize_and_accept_requests() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    signals::reset_stop_state_for_test();

    let socket = unique_path("background-binary.sock");
    let pidfile = unique_path("background-binary.pid");
    let logfile = unique_path("background-binary.log");
    let statefile = unique_path("background-binary.state");

    let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .arg(format!("--unix-listener-path={}", socket.display()))
        .arg(format!("--pidfile={}", pidfile.display()))
        .arg(format!("--logfile={}", logfile.display()))
        .arg(format!("--statefile={}", statefile.display()))
        .status()
        .expect("watchman binary should launch");
    assert!(status.success(), "daemon launcher should exit successfully");

    wait_for_socket(&socket);
    wait_for_file(&pidfile);

    let pid = read_pidfile(&pidfile).expect("daemon pidfile should be readable");
    assert!(
        pid.trim().parse::<u32>().is_ok(),
        "daemon pidfile should contain a numeric pid"
    );

    let mut stream = UnixStream::connect(&socket).expect("should connect to background daemon");
    stream
        .write_all(b"[\"get-sockname\"]\n")
        .expect("get-sockname write should succeed");
    let mut response = vec![0_u8; 4096];
    let read = stream
        .read(&mut response)
        .expect("get-sockname read should succeed");
    let text = String::from_utf8_lossy(&response[..read]);
    assert!(
        text.contains(&socket.display().to_string()),
        "unexpected response: {text}"
    );
    drop(stream);

    send_shutdown_server(&socket);
    wait_for_absence(&socket);
    wait_for_absence(&pidfile);

    let _ = std::fs::remove_file(&logfile);
    let _ = std::fs::remove_file(&statefile);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn binary_restart_makes_saved_clock_fresh() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let socket = unique_path("restart-fresh.sock");
    let pidfile = unique_path("restart-fresh.pid");
    let logfile = unique_path("restart-fresh.log");
    let statefile = unique_path("restart-fresh.state");
    let root = unique_path("restart-fresh-root");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("before.txt"), b"before").unwrap();

    let start = || {
        let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
            .arg(format!("--unix-listener-path={}", socket.display()))
            .arg(format!("--pidfile={}", pidfile.display()))
            .arg(format!("--logfile={}", logfile.display()))
            .arg(format!("--statefile={}", statefile.display()))
            .status()
            .expect("watchman daemon should launch");
        assert!(status.success(), "watchman daemon launch failed: {status}");
        wait_for_socket(&socket);
        wait_for_file(&pidfile);
    };

    start();
    let watched = send_json_request(&socket, &json!(["watch", root.clone()]));
    assert_eq!(watched["watch"], json!(root));
    let initial = send_json_request(
        &socket,
        &json!(["query", root.clone(), {"fields": ["name"]}]),
    );
    let old_clock = initial["clock"].as_str().unwrap().to_string();
    assert_eq!(initial["files"], json!(["before.txt"]));
    send_shutdown_server(&socket);
    wait_for_absence(&socket);
    wait_for_absence(&pidfile);

    start();
    let recovered = send_json_request(
        &socket,
        &json!(["query", root.clone(), {"fields": ["name"], "since": old_clock}]),
    );
    assert_eq!(recovered["is_fresh_instance"], json!(true));
    assert_eq!(recovered["files"], json!(["before.txt"]));
    send_shutdown_server(&socket);
    wait_for_absence(&socket);
    wait_for_absence(&pidfile);

    let _ = std::fs::remove_file(&logfile);
    let _ = std::fs::remove_file(&statefile);
    let _ = std::fs::remove_dir_all(&root);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn binary_startup_log_level_controls_initial_logging_threshold() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let socket = unique_path("startup-log-level.sock");
    let pidfile = unique_path("startup-log-level.pid");
    let logfile = unique_path("startup-log-level.log");
    let statefile = unique_path("startup-log-level.state");

    let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .arg(format!("--unix-listener-path={}", socket.display()))
        .arg(format!("--pidfile={}", pidfile.display()))
        .arg(format!("--logfile={}", logfile.display()))
        .arg(format!("--statefile={}", statefile.display()))
        .arg("--log-level=0")
        .status()
        .expect("watchman binary should launch");
    assert!(status.success(), "daemon launcher should exit successfully");

    wait_for_socket(&socket);
    wait_for_file(&pidfile);

    let logged = send_json_request(&socket, &json!(["log", "debug", "suppressed at startup"]));
    assert_eq!(logged["logged"], json!(true));
    let contents = std::fs::read_to_string(&logfile).unwrap_or_default();
    assert!(!contents.contains("suppressed at startup"));

    let set_level = send_json_request(&socket, &json!(["log-level", "debug"]));
    assert_eq!(set_level["log_level"], json!("debug"));

    let logged = send_json_request(&socket, &json!(["log", "debug", "enabled after update"]));
    assert_eq!(logged["logged"], json!(true));
    let contents = std::fs::read_to_string(&logfile).unwrap_or_default();
    assert!(contents.contains("enabled after update"));

    send_shutdown_server(&socket);
    wait_for_absence(&socket);
    wait_for_absence(&pidfile);

    let _ = std::fs::remove_file(&logfile);
    let _ = std::fs::remove_file(&statefile);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn binary_no_save_state_skips_persisting_watch_and_trigger_state() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    signals::reset_stop_state_for_test();

    let socket = unique_path("no-save-state.sock");
    let pidfile = unique_path("no-save-state.pid");
    let logfile = unique_path("no-save-state.log");
    let statefile = unique_path("no-save-state.state");
    let watch_root = unique_path("no-save-state-root");
    std::fs::create_dir_all(&watch_root).unwrap();

    let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .arg(format!("--unix-listener-path={}", socket.display()))
        .arg(format!("--pidfile={}", pidfile.display()))
        .arg(format!("--logfile={}", logfile.display()))
        .arg(format!("--statefile={}", statefile.display()))
        .arg("--no-save-state")
        .status()
        .expect("watchman binary should launch");
    assert!(status.success(), "daemon launcher should exit successfully");

    wait_for_socket(&socket);
    wait_for_file(&pidfile);

    let watch = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .args(["--sockname", socket.to_str().unwrap(), "watch"])
        .arg(&watch_root)
        .output()
        .expect("watch request should run");
    assert!(watch.status.success(), "watch request failed: {watch:?}");

    let mut trigger = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .args(["-j", "--sockname", socket.to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("trigger request should start");
    trigger
        .stdin
        .as_mut()
        .expect("stdin should be piped")
        .write_all(
            format!(
                "[\"trigger\",\"{}\",{{\"name\":\"persisted\",\"command\":[\"echo\",\"ok\"]}}]",
                watch_root.display()
            )
            .as_bytes(),
        )
        .expect("trigger request write should succeed");
    let trigger = trigger
        .wait_with_output()
        .expect("trigger request should finish");
    assert!(
        trigger.status.success(),
        "trigger request failed: {trigger:?}"
    );

    send_shutdown_server(&socket);
    wait_for_absence(&socket);
    wait_for_absence(&pidfile);

    assert!(
        !statefile.exists(),
        "--no-save-state daemon should not leave a statefile behind"
    );

    let _ = std::fs::remove_file(&logfile);
    let _ = std::fs::remove_dir_all(&watch_root);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn binary_background_startup_reports_bind_failures() {
    let _guard = lifecycle_test_lock();

    let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .arg("--unix-listener-path=/root/definitely-nope/watchman.sock")
        .status()
        .expect("watchman binary should launch");
    assert!(
        !status.success(),
        "daemon launcher should fail when the socket cannot be bound"
    );
}

#[cfg(unix)]
#[test]
fn binary_accepts_no_site_spawner_daemon_flag() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    signals::reset_stop_state_for_test();

    let socket = unique_path("daemon-no-site-spawner.sock");
    let pidfile = unique_path("daemon-no-site-spawner.pid");
    let logfile = unique_path("daemon-no-site-spawner.log");
    let statefile = unique_path("daemon-no-site-spawner.state");

    let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .args([
            "--foreground",
            "-S",
            "--unix-listener-path",
            socket.to_str().unwrap(),
            "--pidfile",
            pidfile.to_str().unwrap(),
            "--logfile",
            logfile.to_str().unwrap(),
            "--statefile",
            statefile.to_str().unwrap(),
        ])
        .env("WATCHMAN_RUST_EXIT_AFTER_BIND", "1")
        .status()
        .expect("watchman binary should launch with -S");
    assert!(status.success(), "daemon launcher should accept -S");

    assert!(
        socket.exists(),
        "socket should be created before test exit hook"
    );
    assert!(
        pidfile.exists(),
        "pidfile should be created before test exit hook"
    );

    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_file(&pidfile);
    let _ = std::fs::remove_file(&logfile);
    let _ = std::fs::remove_file(&statefile);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn binary_version_flags_print_bare_package_version() {
    let expected = format!("{}\n", env!("CARGO_PKG_VERSION"));

    let long = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .arg("--version")
        .output()
        .expect("watchman --version should run");
    assert!(long.status.success(), "--version failed: {long:?}");
    assert_eq!(String::from_utf8(long.stdout).unwrap(), expected);

    let short = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .arg("-v")
        .output()
        .expect("watchman -v should run");
    assert!(short.status.success(), "-v failed: {short:?}");
    assert_eq!(String::from_utf8(short.stdout).unwrap(), expected);
}

#[cfg(unix)]
#[test]
fn binary_cli_request_mode_discovers_socket_and_proxies_get_sockname() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    signals::reset_stop_state_for_test();

    let socket = unique_path("cli-get-sockname.sock");
    let pidfile = unique_path("cli-get-sockname.pid");
    let logfile = unique_path("cli-get-sockname.log");
    let statefile = unique_path("cli-get-sockname.state");

    let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .arg(format!("--unix-listener-path={}", socket.display()))
        .arg(format!("--pidfile={}", pidfile.display()))
        .arg(format!("--logfile={}", logfile.display()))
        .arg(format!("--statefile={}", statefile.display()))
        .status()
        .expect("watchman binary should launch");
    assert!(status.success(), "daemon launcher should exit successfully");

    wait_for_socket(&socket);
    wait_for_file(&pidfile);

    let output = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .args(["--output-encoding", "bser-v2", "get-sockname"])
        .output()
        .expect("watchman cli request should run");
    assert!(output.status.success(), "cli request failed: {output:?}");

    assert_independent_sockname_response(&output.stdout, &socket, true);

    send_shutdown_server(&socket);
    wait_for_absence(&socket);
    wait_for_absence(&pidfile);

    let _ = std::fs::remove_file(&logfile);
    let _ = std::fs::remove_file(&statefile);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn binary_cli_request_mode_accepts_no_spawn_compat_flag() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    signals::reset_stop_state_for_test();

    let socket = unique_path("cli-no-spawn.sock");
    let pidfile = unique_path("cli-no-spawn.pid");
    let logfile = unique_path("cli-no-spawn.log");
    let statefile = unique_path("cli-no-spawn.state");

    let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .arg(format!("--unix-listener-path={}", socket.display()))
        .arg(format!("--pidfile={}", pidfile.display()))
        .arg(format!("--logfile={}", logfile.display()))
        .arg(format!("--statefile={}", statefile.display()))
        .status()
        .expect("watchman binary should launch");
    assert!(status.success(), "daemon launcher should exit successfully");

    wait_for_socket(&socket);
    wait_for_file(&pidfile);

    let output = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .args(["--no-spawn", "--output-encoding", "bser-v2", "get-sockname"])
        .output()
        .expect("watchman cli request should run");
    assert!(output.status.success(), "cli request failed: {output:?}");

    assert_independent_sockname_response(&output.stdout, &socket, true);

    send_shutdown_server(&socket);
    wait_for_absence(&socket);
    wait_for_absence(&pidfile);

    let _ = std::fs::remove_file(&logfile);
    let _ = std::fs::remove_file(&statefile);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn binary_cli_request_mode_uses_client_mode_query_when_no_spawn_has_no_daemon() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    signals::reset_stop_state_for_test();

    let runtime_dir = secure_runtime_dir("cli-client-mode-runtime");
    let root = unique_path("cli-client-mode-root");
    std::fs::create_dir_all(root.join("nested")).expect("test root should be created");
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").expect("config should be written");
    std::fs::write(root.join("nested/existing.txt"), b"existing\n")
        .expect("fixture file should be written");

    let mut child = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .env("XDG_RUNTIME_DIR", &runtime_dir)
        .env_remove("WATCHMAN_SOCK")
        .args(["-j", "--no-spawn"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("watchman cli request should run");
    child
        .stdin
        .as_mut()
        .expect("stdin should be piped")
        .write_all(format!(r#"["query","{}",{{"fields":["name"]}}]"#, root.display()).as_bytes())
        .expect("json request write should succeed");
    let output = child
        .wait_with_output()
        .expect("watchman cli request should finish");
    assert!(output.status.success(), "cli request failed: {output:?}");

    let response: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("cli output should be json");
    let files = response["files"]
        .as_array()
        .expect("query response should include files")
        .iter()
        .filter_map(|value| value.as_str())
        .collect::<Vec<_>>();
    assert!(
        files.contains(&"nested/existing.txt"),
        "client mode query should crawl the working tree: {response:?}"
    );

    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn binary_cli_request_mode_no_local_disables_client_mode_query() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    signals::reset_stop_state_for_test();

    let runtime_dir = secure_runtime_dir("cli-no-local-runtime");
    let root = unique_path("cli-no-local-root");
    std::fs::create_dir_all(&root).expect("test root should be created");
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").expect("config should be written");

    let mut child = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .env("XDG_RUNTIME_DIR", &runtime_dir)
        .env_remove("WATCHMAN_SOCK")
        .args(["-j", "--no-spawn", "--no-local"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("watchman cli request should run");
    child
        .stdin
        .as_mut()
        .expect("stdin should be piped")
        .write_all(format!(r#"["query","{}",{{"fields":["name"]}}]"#, root.display()).as_bytes())
        .expect("json request write should succeed");
    let output = child
        .wait_with_output()
        .expect("watchman cli request should finish");
    assert!(
        !output.status.success(),
        "--no-local should disable client mode fallback when no daemon is available: {output:?}"
    );

    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn binary_cli_request_mode_accepts_json_command_stdin() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    signals::reset_stop_state_for_test();

    let socket = unique_path("cli-json-command.sock");
    let pidfile = unique_path("cli-json-command.pid");
    let logfile = unique_path("cli-json-command.log");
    let statefile = unique_path("cli-json-command.state");

    let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .arg(format!("--unix-listener-path={}", socket.display()))
        .arg(format!("--pidfile={}", pidfile.display()))
        .arg(format!("--logfile={}", logfile.display()))
        .arg(format!("--statefile={}", statefile.display()))
        .status()
        .expect("watchman binary should launch");
    assert!(status.success(), "daemon launcher should exit successfully");

    wait_for_socket(&socket);
    wait_for_file(&pidfile);

    let mut child = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .args(["-j", "--sockname", socket.to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("watchman json-command request should start");
    child
        .stdin
        .as_mut()
        .expect("stdin should be piped")
        .write_all(br#"["get-sockname"]"#)
        .expect("stdin request write should succeed");
    let output = child
        .wait_with_output()
        .expect("watchman json-command request should finish");
    assert!(output.status.success(), "cli request failed: {output:?}");

    let response: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("cli output should be json");
    assert_eq!(response["sockname"], socket.display().to_string());

    send_shutdown_server(&socket);
    wait_for_absence(&socket);
    wait_for_absence(&pidfile);

    let _ = std::fs::remove_file(&logfile);
    let _ = std::fs::remove_file(&statefile);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn binary_cli_request_mode_reports_cli_validated_errors_before_connecting() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    signals::reset_stop_state_for_test();

    let runtime_dir = secure_runtime_dir("cli-validated-runtime");

    let mut child = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .env("XDG_RUNTIME_DIR", &runtime_dir)
        .env_remove("WATCHMAN_SOCK")
        .args(["-j", "--no-spawn", "--no-local"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("watchman cli request should run");
    child
        .stdin
        .as_mut()
        .expect("stdin should be piped")
        .write_all(br#"["get-config"]"#)
        .expect("json request write should succeed");
    let output = child
        .wait_with_output()
        .expect("watchman cli request should finish");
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
    assert_eq!(response["version"], env!("CARGO_PKG_VERSION"));
    assert!(
        String::from_utf8_lossy(&output.stderr).trim().is_empty(),
        "unexpected stderr: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );

    let _ = std::fs::remove_dir_all(&runtime_dir);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn binary_cli_request_mode_accepts_named_pipe_path_for_compatibility() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    signals::reset_stop_state_for_test();

    let socket = unique_path("cli-named-pipe-compat.sock");
    let pidfile = unique_path("cli-named-pipe-compat.pid");
    let logfile = unique_path("cli-named-pipe-compat.log");
    let statefile = unique_path("cli-named-pipe-compat.state");

    let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .arg(format!("--unix-listener-path={}", socket.display()))
        .arg(format!("--pidfile={}", pidfile.display()))
        .arg(format!("--logfile={}", logfile.display()))
        .arg(format!("--statefile={}", statefile.display()))
        .status()
        .expect("watchman binary should launch");
    assert!(status.success(), "daemon launcher should exit successfully");

    wait_for_socket(&socket);
    wait_for_file(&pidfile);

    let output = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .args([
            "--named-pipe-path",
            "\\\\.\\pipe\\watchman-test",
            "--sockname",
            socket.to_str().unwrap(),
            "get-sockname",
        ])
        .output()
        .expect("watchman cli request should run");
    assert!(output.status.success(), "cli request failed: {output:?}");

    let response: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("cli output should be json");
    assert_eq!(response["sockname"], socket.display().to_string());

    send_shutdown_server(&socket);
    wait_for_absence(&socket);
    wait_for_absence(&pidfile);

    let _ = std::fs::remove_file(&logfile);
    let _ = std::fs::remove_file(&statefile);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn binary_cli_request_mode_server_encoding_json_is_independent_of_output_encoding() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    signals::reset_stop_state_for_test();

    let socket = unique_path("cli-server-encoding-json.sock");
    let pidfile = unique_path("cli-server-encoding-json.pid");
    let logfile = unique_path("cli-server-encoding-json.log");
    let statefile = unique_path("cli-server-encoding-json.state");

    let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .arg(format!("--unix-listener-path={}", socket.display()))
        .arg(format!("--pidfile={}", pidfile.display()))
        .arg(format!("--logfile={}", logfile.display()))
        .arg(format!("--statefile={}", statefile.display()))
        .status()
        .expect("watchman binary should launch");
    assert!(status.success(), "daemon launcher should exit successfully");

    wait_for_socket(&socket);
    wait_for_file(&pidfile);

    let output = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .args([
            "--server-encoding",
            "json",
            "--output-encoding",
            "bser-v2",
            "--sockname",
            socket.to_str().unwrap(),
            "get-sockname",
        ])
        .output()
        .expect("watchman cli request should run");
    assert!(output.status.success(), "cli request failed: {output:?}");
    assert!(
        output.stdout.starts_with(&[0, 2]),
        "expected bser-v2 CLI output framing, got {:?}",
        output.stdout.get(..8).unwrap_or(&output.stdout)
    );

    assert_independent_sockname_response(&output.stdout, &socket, false);

    send_shutdown_server(&socket);
    wait_for_absence(&socket);
    wait_for_absence(&pidfile);

    let _ = std::fs::remove_file(&logfile);
    let _ = std::fs::remove_file(&statefile);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn binary_cli_request_mode_accepts_bser_json_command_stdin_and_defaults_output_to_bser() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    signals::reset_stop_state_for_test();

    let socket = unique_path("cli-json-command-bser.sock");
    let pidfile = unique_path("cli-json-command-bser.pid");
    let logfile = unique_path("cli-json-command-bser.log");
    let statefile = unique_path("cli-json-command-bser.state");

    let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .arg(format!("--unix-listener-path={}", socket.display()))
        .arg(format!("--pidfile={}", pidfile.display()))
        .arg(format!("--logfile={}", logfile.display()))
        .arg(format!("--statefile={}", statefile.display()))
        .status()
        .expect("watchman binary should launch");
    assert!(status.success(), "daemon launcher should exit successfully");

    wait_for_socket(&socket);
    wait_for_file(&pidfile);

    let request = serde_bser::ser::serialize(Vec::new(), vec![json!("get-sockname")])
        .expect("bser request should serialize");

    let mut child = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .args(["-j", "--sockname", socket.to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("watchman bser json-command request should start");
    child
        .stdin
        .as_mut()
        .expect("stdin should be piped")
        .write_all(&request)
        .expect("bser stdin request write should succeed");
    let output = child
        .wait_with_output()
        .expect("watchman bser json-command request should finish");
    assert!(output.status.success(), "cli request failed: {output:?}");
    assert!(
        output.stdout.starts_with(&[0, 2]),
        "expected implicit bser-v2 output framing for bser-v2 stdin, got {:?}",
        output.stdout.get(..8).unwrap_or(&output.stdout)
    );

    assert_independent_sockname_response(&output.stdout, &socket, false);

    send_shutdown_server(&socket);
    wait_for_absence(&socket);
    wait_for_absence(&pidfile);

    let _ = std::fs::remove_file(&logfile);
    let _ = std::fs::remove_file(&statefile);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn binary_cli_request_mode_no_pretty_overrides_pretty() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    signals::reset_stop_state_for_test();

    let socket = unique_path("cli-no-pretty.sock");
    let pidfile = unique_path("cli-no-pretty.pid");
    let logfile = unique_path("cli-no-pretty.log");
    let statefile = unique_path("cli-no-pretty.state");

    let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .arg(format!("--unix-listener-path={}", socket.display()))
        .arg(format!("--pidfile={}", pidfile.display()))
        .arg(format!("--logfile={}", logfile.display()))
        .arg(format!("--statefile={}", statefile.display()))
        .status()
        .expect("watchman binary should launch");
    assert!(status.success(), "daemon launcher should exit successfully");

    wait_for_socket(&socket);
    wait_for_file(&pidfile);

    let output = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .args([
            "--pretty",
            "--no-pretty",
            "--sockname",
            socket.to_str().unwrap(),
            "get-sockname",
        ])
        .output()
        .expect("watchman cli request should run");
    assert!(output.status.success(), "cli request failed: {output:?}");

    let stdout = String::from_utf8(output.stdout).expect("cli output should be UTF-8");
    assert!(
        !stdout.contains("\n  "),
        "expected compact JSON output after --no-pretty override, got: {stdout}"
    );
    let response: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("cli output should be valid JSON");
    assert_eq!(response["sockname"], socket.display().to_string());

    send_shutdown_server(&socket);
    wait_for_absence(&socket);
    wait_for_absence(&pidfile);

    let _ = std::fs::remove_file(&logfile);
    let _ = std::fs::remove_file(&statefile);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn binary_cli_request_mode_persistent_waits_for_server_close() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    signals::reset_stop_state_for_test();

    let socket = unique_path("cli-persistent.sock");
    let pidfile = unique_path("cli-persistent.pid");
    let logfile = unique_path("cli-persistent.log");
    let statefile = unique_path("cli-persistent.state");

    let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .arg(format!("--unix-listener-path={}", socket.display()))
        .arg(format!("--pidfile={}", pidfile.display()))
        .arg(format!("--logfile={}", logfile.display()))
        .arg(format!("--statefile={}", statefile.display()))
        .status()
        .expect("watchman binary should launch");
    assert!(status.success(), "daemon launcher should exit successfully");

    wait_for_socket(&socket);
    wait_for_file(&pidfile);

    let mut child = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .args([
            "--persistent",
            "--sockname",
            socket.to_str().unwrap(),
            "get-sockname",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .expect("watchman persistent request should start");

    std::thread::sleep(Duration::from_millis(250));
    assert!(
        child
            .try_wait()
            .expect("persistent child wait should succeed")
            .is_none(),
        "persistent request should remain attached until the server closes the socket"
    );

    send_shutdown_server(&socket);
    let output = child
        .wait_with_output()
        .expect("watchman persistent request should finish after shutdown");
    assert!(
        !output.status.success(),
        "persistent cli request should report EOF after shutdown: {output:?}"
    );

    let response: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("cli output should be json");
    assert_eq!(response["sockname"], socket.display().to_string());

    wait_for_absence(&socket);
    wait_for_absence(&pidfile);

    let _ = std::fs::remove_file(&logfile);
    let _ = std::fs::remove_file(&statefile);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn binary_cli_request_mode_auto_spawns_daemon_when_discovery_is_missing() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    signals::reset_stop_state_for_test();

    let runtime_dir = secure_runtime_dir("cli-auto-spawn-runtime");

    let previous_runtime_dir = std::env::var_os("XDG_RUNTIME_DIR");
    let previous_watchman_sock = std::env::var_os("WATCHMAN_SOCK");
    std::env::set_var("XDG_RUNTIME_DIR", &runtime_dir);
    std::env::remove_var("WATCHMAN_SOCK");

    let discovery = watchman::daemon::discovery_file_path();
    let socket = watchman::daemon::default_socket_path();
    let _ = std::fs::remove_file(&discovery);
    let _ = std::fs::remove_file(&socket);

    let output = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .args(["--output-encoding", "bser-v2", "get-sockname"])
        .output()
        .expect("watchman cli request should auto-spawn");
    assert!(output.status.success(), "cli request failed: {output:?}");

    assert_independent_sockname_response(&output.stdout, &socket, true);
    wait_for_socket(&socket);
    wait_for_file(&discovery);

    send_shutdown_server(&socket);
    wait_for_absence(&socket);
    wait_for_absence(&discovery);

    if let Some(value) = previous_runtime_dir {
        std::env::set_var("XDG_RUNTIME_DIR", value);
    } else {
        std::env::remove_var("XDG_RUNTIME_DIR");
    }
    if let Some(value) = previous_watchman_sock {
        std::env::set_var("WATCHMAN_SOCK", value);
    } else {
        std::env::remove_var("WATCHMAN_SOCK");
    }
    let _ = std::fs::remove_dir_all(&runtime_dir);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn binary_cli_request_mode_explicit_sockname_auto_spawns_daemon() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    signals::reset_stop_state_for_test();

    let runtime_dir = secure_runtime_dir("cli-explicit-spawn-runtime");
    let socket = runtime_dir.join("watchman-explicit.sock");
    let pidfile = runtime_dir.join("watchman-explicit.pid");
    let logfile = runtime_dir.join("watchman-explicit.log");
    let statefile = runtime_dir.join("watchman-explicit.state");

    let previous_runtime_dir = std::env::var_os("XDG_RUNTIME_DIR");
    let previous_watchman_sock = std::env::var_os("WATCHMAN_SOCK");
    std::env::set_var("XDG_RUNTIME_DIR", &runtime_dir);
    std::env::remove_var("WATCHMAN_SOCK");

    let output = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .args([
            "--sockname",
            socket.to_str().unwrap(),
            "--pidfile",
            pidfile.to_str().unwrap(),
            "--logfile",
            logfile.to_str().unwrap(),
            "--statefile",
            statefile.to_str().unwrap(),
            "--output-encoding",
            "bser-v2",
            "get-sockname",
        ])
        .output()
        .expect("watchman cli request should auto-spawn with explicit sockname");
    assert!(output.status.success(), "cli request failed: {output:?}");

    assert_independent_sockname_response(&output.stdout, &socket, true);
    wait_for_socket(&socket);
    wait_for_file(&pidfile);

    send_shutdown_server(&socket);
    wait_for_absence(&socket);
    wait_for_absence(&pidfile);

    if let Some(value) = previous_runtime_dir {
        std::env::set_var("XDG_RUNTIME_DIR", value);
    } else {
        std::env::remove_var("XDG_RUNTIME_DIR");
    }
    if let Some(value) = previous_watchman_sock {
        std::env::set_var("WATCHMAN_SOCK", value);
    } else {
        std::env::remove_var("WATCHMAN_SOCK");
    }
    let _ = std::fs::remove_file(&logfile);
    let _ = std::fs::remove_file(&statefile);
    let _ = std::fs::remove_dir_all(&runtime_dir);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn binary_cli_request_mode_no_spawn_uses_default_socket_when_discovery_is_missing() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    signals::reset_stop_state_for_test();

    let runtime_dir = secure_runtime_dir("cli-no-spawn-default-runtime");

    let previous_runtime_dir = std::env::var_os("XDG_RUNTIME_DIR");
    let previous_watchman_sock = std::env::var_os("WATCHMAN_SOCK");
    std::env::set_var("XDG_RUNTIME_DIR", &runtime_dir);
    std::env::remove_var("WATCHMAN_SOCK");

    let discovery = watchman::daemon::discovery_file_path();
    let socket = watchman::daemon::default_socket_path();
    let pidfile = unique_path("cli-no-spawn-default.pid");
    let logfile = unique_path("cli-no-spawn-default.log");
    let statefile = unique_path("cli-no-spawn-default.state");

    let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .arg(format!("--unix-listener-path={}", socket.display()))
        .arg(format!("--pidfile={}", pidfile.display()))
        .arg(format!("--logfile={}", logfile.display()))
        .arg(format!("--statefile={}", statefile.display()))
        .status()
        .expect("watchman binary should launch");
    assert!(status.success(), "daemon launcher should exit successfully");

    wait_for_socket(&socket);
    wait_for_file(&pidfile);
    wait_for_file(&discovery);
    std::fs::remove_file(&discovery).expect("discovery file should be removable");

    let output = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .args(["--no-spawn", "--output-encoding", "bser-v2", "get-sockname"])
        .output()
        .expect("watchman cli request should run without spawning");
    assert!(output.status.success(), "cli request failed: {output:?}");

    assert_independent_sockname_response(&output.stdout, &socket, true);

    send_shutdown_server(&socket);
    wait_for_absence(&socket);
    wait_for_absence(&pidfile);

    if let Some(value) = previous_runtime_dir {
        std::env::set_var("XDG_RUNTIME_DIR", value);
    } else {
        std::env::remove_var("XDG_RUNTIME_DIR");
    }
    if let Some(value) = previous_watchman_sock {
        std::env::set_var("WATCHMAN_SOCK", value);
    } else {
        std::env::remove_var("WATCHMAN_SOCK");
    }
    let _ = std::fs::remove_file(&logfile);
    let _ = std::fs::remove_file(&statefile);
    let _ = std::fs::remove_dir_all(&runtime_dir);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn binary_cli_request_mode_rejects_bser_v1_output_encoding() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    signals::reset_stop_state_for_test();

    let socket = unique_path("cli-bser-v1.sock");
    let pidfile = unique_path("cli-bser-v1.pid");
    let logfile = unique_path("cli-bser-v1.log");
    let statefile = unique_path("cli-bser-v1.state");

    let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .arg(format!("--unix-listener-path={}", socket.display()))
        .arg(format!("--pidfile={}", pidfile.display()))
        .arg(format!("--logfile={}", logfile.display()))
        .arg(format!("--statefile={}", statefile.display()))
        .status()
        .expect("watchman binary should launch");
    assert!(status.success(), "daemon launcher should exit successfully");

    wait_for_socket(&socket);
    wait_for_file(&pidfile);

    let output = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .args(["--output-encoding", "bser-v1", "get-sockname"])
        .output()
        .expect("watchman cli request should run");
    assert!(
        !output.status.success(),
        "cli request unexpectedly succeeded: {output:?}"
    );
    assert_eq!(output.status.code(), Some(64));
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("Invalid encoding 'bser-v1', use one of json, bser or bser-v2"),
        "unexpected stderr: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );

    send_shutdown_server(&socket);
    wait_for_absence(&socket);
    wait_for_absence(&pidfile);

    let _ = std::fs::remove_file(&logfile);
    let _ = std::fs::remove_file(&statefile);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn binary_cli_request_mode_accepts_upstream_bser_output_encoding_alias() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    signals::reset_stop_state_for_test();

    let socket = unique_path("cli-bser-alias.sock");
    let pidfile = unique_path("cli-bser-alias.pid");
    let logfile = unique_path("cli-bser-alias.log");
    let statefile = unique_path("cli-bser-alias.state");

    let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .arg(format!("--unix-listener-path={}", socket.display()))
        .arg(format!("--pidfile={}", pidfile.display()))
        .arg(format!("--logfile={}", logfile.display()))
        .arg(format!("--statefile={}", statefile.display()))
        .status()
        .expect("watchman binary should launch");
    assert!(status.success(), "daemon launcher should exit successfully");

    wait_for_socket(&socket);
    wait_for_file(&pidfile);

    let output = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .args(["--output-encoding", "bser", "get-sockname"])
        .output()
        .expect("watchman cli request should run");
    assert!(output.status.success(), "cli request failed: {output:?}");
    assert!(
        output.stdout.starts_with(&[0, 1]),
        "expected bser alias to use v1 framing, got: {:?}",
        output.stdout.get(..8).unwrap_or(&output.stdout)
    );

    let response = decode_bser_v1_response(&output.stdout);
    let expected_sockname = socket.display().to_string();
    assert_eq!(
        response
            .object_field(b"sockname")
            .and_then(IndependentBserValue::as_text),
        Some(expected_sockname.as_str())
    );

    send_shutdown_server(&socket);
    wait_for_absence(&socket);
    wait_for_absence(&pidfile);

    let _ = std::fs::remove_file(&logfile);
    let _ = std::fs::remove_file(&statefile);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn binary_cli_request_mode_prints_multiple_json_envelopes() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    signals::reset_stop_state_for_test();

    let socket = unique_path("cli-multi-envelope.sock");
    let pidfile = unique_path("cli-multi-envelope.pid");
    let logfile = unique_path("cli-multi-envelope.log");
    let statefile = unique_path("cli-multi-envelope.state");
    let root = unique_path("cli-multi-envelope-root");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

    let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .arg(format!("--unix-listener-path={}", socket.display()))
        .arg(format!("--pidfile={}", pidfile.display()))
        .arg(format!("--logfile={}", logfile.display()))
        .arg(format!("--statefile={}", statefile.display()))
        .status()
        .expect("watchman binary should launch");
    assert!(status.success(), "daemon launcher should exit successfully");

    wait_for_socket(&socket);
    wait_for_file(&pidfile);

    let watch_output = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .args([
            "--sockname",
            socket.to_str().unwrap(),
            "watch-project",
            root.to_str().unwrap(),
        ])
        .output()
        .expect("watch-project cli request should run");
    assert!(
        watch_output.status.success(),
        "watch-project cli request failed: {watch_output:?}"
    );

    let mut subscribe_process = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .args(["--json-command", "--sockname", socket.to_str().unwrap()])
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

    send_shutdown_server(&socket);
    wait_for_absence(&socket);
    wait_for_absence(&pidfile);

    let _ = std::fs::remove_file(&logfile);
    let _ = std::fs::remove_file(&statefile);
    let _ = std::fs::remove_dir_all(&root);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn binary_accepts_split_style_sockname_alias_for_daemon_startup() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let socket = unique_path("cli-sockname-alias.sock");
    let pidfile = unique_path("cli-sockname-alias.pid");
    let logfile = unique_path("cli-sockname-alias.log");
    let statefile = unique_path("cli-sockname-alias.state");

    let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .args([
            "--foreground",
            "--sockname",
            socket.to_str().unwrap(),
            "--pidfile",
            pidfile.to_str().unwrap(),
            "--logfile",
            logfile.to_str().unwrap(),
            "--statefile",
            statefile.to_str().unwrap(),
        ])
        .env("WATCHMAN_RUST_EXIT_AFTER_BIND", "1")
        .status()
        .expect("watchman binary should launch with split-style sockname args");
    assert!(
        status.success(),
        "daemon launcher should accept split-style sockname args"
    );

    assert!(
        socket.exists(),
        "socket should be created before test exit hook"
    );
    assert!(
        pidfile.exists(),
        "pidfile should be created before test exit hook"
    );

    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_file(&pidfile);
    let _ = std::fs::remove_file(&logfile);
    let _ = std::fs::remove_file(&statefile);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn binary_accepts_upstream_short_daemon_aliases_for_startup() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let socket = unique_path("cli-short-alias.sock");
    let pidfile = unique_path("cli-short-alias.pid");
    let logfile = unique_path("cli-short-alias.log");
    let statefile = unique_path("cli-short-alias.state");

    let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .args([
            "-f",
            "-u",
            socket.to_str().unwrap(),
            "-o",
            logfile.to_str().unwrap(),
            "--pidfile",
            pidfile.to_str().unwrap(),
            "--statefile",
            statefile.to_str().unwrap(),
        ])
        .env("WATCHMAN_RUST_EXIT_AFTER_BIND", "1")
        .status()
        .expect("watchman binary should launch with short daemon aliases");
    assert!(
        status.success(),
        "daemon launcher should accept upstream short daemon aliases"
    );

    assert!(
        socket.exists(),
        "socket should be created before test exit hook"
    );
    assert!(
        pidfile.exists(),
        "pidfile should be created before test exit hook"
    );

    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_file(&pidfile);
    let _ = std::fs::remove_file(&logfile);
    let _ = std::fs::remove_file(&statefile);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn binary_accepts_named_pipe_path_for_compatibility_on_unix_startup() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let socket = unique_path("cli-named-pipe-startup.sock");
    let pidfile = unique_path("cli-named-pipe-startup.pid");
    let logfile = unique_path("cli-named-pipe-startup.log");
    let statefile = unique_path("cli-named-pipe-startup.state");

    let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .args([
            "--foreground",
            "--unix-listener-path",
            socket.to_str().unwrap(),
            "--named-pipe-path",
            "\\\\.\\pipe\\watchman-test",
            "--pidfile",
            pidfile.to_str().unwrap(),
            "--logfile",
            logfile.to_str().unwrap(),
            "--statefile",
            statefile.to_str().unwrap(),
        ])
        .env("WATCHMAN_RUST_EXIT_AFTER_BIND", "1")
        .status()
        .expect("watchman binary should launch with named-pipe compatibility flag");
    assert!(
        status.success(),
        "daemon launcher should accept named-pipe compatibility flag"
    );

    assert!(
        socket.exists(),
        "socket should be created before test exit hook"
    );
    assert!(
        pidfile.exists(),
        "pidfile should be created before test exit hook"
    );

    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_file(&pidfile);
    let _ = std::fs::remove_file(&logfile);
    let _ = std::fs::remove_file(&statefile);
    signals::reset_stop_state_for_test();
}

struct EnvVarGuard {
    key: &'static str,
    old: Option<std::ffi::OsString>,
}

impl EnvVarGuard {
    fn set<K: AsRef<std::ffi::OsStr>>(key: &'static str, value: K) -> Self {
        let old = std::env::var_os(key);
        std::env::set_var(key, value);
        Self { key, old }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        match self.old.as_ref() {
            Some(value) => std::env::set_var(self.key, value),
            None => std::env::remove_var(self.key),
        }
    }
}

#[cfg(unix)]
fn secure_runtime_dir(name: &str) -> PathBuf {
    let path = unique_path(name);
    ensure_runtime_directory(&path, Uid::effective()).unwrap();
    path
}

#[cfg(unix)]
fn cleanup_runtime_dir(path: &std::path::Path) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    let _ = std::fs::remove_dir_all(path);
}

#[cfg(unix)]
fn socket_args(socket: PathBuf, pidfile: PathBuf) -> Args {
    Args {
        foreground: true,
        inetd: false,
        no_site_spawner: false,
        unix_listener_path: socket,
        named_pipe_path: None,
        logfile: None,
        log_level: None,
        verbose: false,
        statefile: None,
        no_save_state: false,
        pidfile: Some(pidfile),
    }
}

#[cfg(unix)]
fn run_inetd_startup(
    socket: &std::path::Path,
    config: &std::path::Path,
    socket_mode: u32,
) -> std::process::Output {
    run_inetd_startup_with_path(socket, socket, config, socket_mode)
}

#[cfg(unix)]
fn run_inetd_startup_with_path(
    bound_socket: &std::path::Path,
    configured_socket: &std::path::Path,
    config: &std::path::Path,
    socket_mode: u32,
) -> std::process::Output {
    let listener = UnixListener::bind(bound_socket).unwrap();
    std::fs::set_permissions(bound_socket, std::fs::Permissions::from_mode(socket_mode)).unwrap();
    let stdin_fd = unsafe { libc::dup(listener.as_raw_fd()) };
    assert!(stdin_fd >= 0, "dup should succeed for inetd listener");
    assert_eq!(unsafe { libc::fchmod(stdin_fd, socket_mode) }, 0);
    let stdin_file = unsafe { std::fs::File::from_raw_fd(stdin_fd) };

    let output = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .args([
            "--foreground",
            "--inetd",
            "--unix-listener-path",
            configured_socket.to_str().unwrap(),
        ])
        .env("WATCHMAN_CONFIG_FILE", config)
        .env("WATCHMAN_RUST_EXIT_AFTER_BIND", "1")
        .stdin(Stdio::from(stdin_file))
        .output()
        .expect("watchman inetd daemon should launch");
    drop(listener);
    output
}

#[cfg(unix)]
#[test]
fn binary_foreground_without_socket_uses_default_runtime_socket() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    signals::reset_stop_state_for_test();

    // ponytail: short path to stay under Unix SUN_LEN; unique_path is too long on macOS
    let runtime_dir = secure_runtime_dir("default-runtime-socket");
    let pidfile = runtime_dir.join("watchman-default.pid");

    {
        let _runtime_dir_guard = EnvVarGuard::set("XDG_RUNTIME_DIR", &runtime_dir);
        let socket = watchman::daemon::default_socket_path();

        let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
            .args(["--foreground", "--pidfile", pidfile.to_str().unwrap()])
            .env("WATCHMAN_RUST_EXIT_AFTER_BIND", "1")
            .status()
            .expect("watchman binary should launch with default runtime socket");
        assert!(
            status.success(),
            "daemon should start with default runtime socket"
        );
        assert!(socket.exists(), "default runtime socket should be created");
        assert!(pidfile.exists(), "pidfile should be created");
    }

    let _ = std::fs::remove_dir_all(&runtime_dir);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn binary_named_pipe_only_on_unix_uses_default_runtime_socket() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    signals::reset_stop_state_for_test();

    // ponytail: short path to stay under Unix SUN_LEN; unique_path is too long on macOS
    let runtime_dir = secure_runtime_dir("named-pipe-runtime-socket");

    {
        let _runtime_dir_guard = EnvVarGuard::set("XDG_RUNTIME_DIR", &runtime_dir);
        let socket = watchman::daemon::default_socket_path();

        let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
            .args([
                "--foreground",
                "--named-pipe-path",
                "\\\\.\\pipe\\watchman-test",
            ])
            .env("WATCHMAN_RUST_EXIT_AFTER_BIND", "1")
            .status()
            .expect("watchman binary should ignore named-pipe-path on unix");
        assert!(
            status.success(),
            "daemon should start with named-pipe-path ignored"
        );
        assert!(
            socket.exists(),
            "default runtime socket should be created despite named-pipe-path"
        );
    }

    let _ = std::fs::remove_dir_all(&runtime_dir);
    signals::reset_stop_state_for_test();
}

#[cfg(windows)]
#[test]
fn binary_foreground_without_named_pipe_uses_default_named_pipe() {
    let _guard = lifecycle_test_lock();

    let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .arg("--foreground")
        .env("WATCHMAN_RUST_EXIT_AFTER_BIND", "1")
        .status()
        .expect("watchman binary should launch with the default named pipe");
    assert!(
        status.success(),
        "daemon should start with the default named pipe"
    );

    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn binary_accepts_bare_sockname_alias_for_daemon_startup() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let runtime_dir = secure_runtime_dir("cli-bare-sockname-runtime");
    let socket = runtime_dir.join("watchman.sock");

    let previous_runtime_dir = std::env::var_os("XDG_RUNTIME_DIR");
    std::env::set_var("XDG_RUNTIME_DIR", &runtime_dir);
    let discovery = watchman::daemon::discovery_file_path();

    let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .arg(format!("--sockname={}", socket.display()))
        .env("WATCHMAN_RUST_EXIT_AFTER_BIND", "1")
        .status()
        .expect("watchman binary should launch with bare sockname alias");
    assert!(
        status.success(),
        "daemon launcher should accept bare sockname alias"
    );

    wait_for_socket(&socket);
    wait_for_file(&discovery);
    let published = std::fs::read_to_string(&discovery).expect("discovery file should be readable");
    assert_eq!(published.trim(), socket.display().to_string());

    if let Some(value) = previous_runtime_dir {
        std::env::set_var("XDG_RUNTIME_DIR", value);
    } else {
        std::env::remove_var("XDG_RUNTIME_DIR");
    }

    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_file(&discovery);
    let _ = std::fs::remove_dir_all(&runtime_dir);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn binary_bare_sockname_alias_reconnects_to_running_daemon_with_same_spawn_flags() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let runtime_dir = secure_runtime_dir("cli-bare-sockname-reconnect-runtime");
    let socket = runtime_dir.join("watchman.sock");
    let pidfile = runtime_dir.join("watchman.pid");
    let logfile = runtime_dir.join("watchman.log");
    let statefile = runtime_dir.join("watchman.state");

    let previous_runtime_dir = std::env::var_os("XDG_RUNTIME_DIR");
    std::env::set_var("XDG_RUNTIME_DIR", &runtime_dir);

    let first = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .args([
            "--sockname",
            socket.to_str().unwrap(),
            "--pidfile",
            pidfile.to_str().unwrap(),
            "--logfile",
            logfile.to_str().unwrap(),
            "--statefile",
            statefile.to_str().unwrap(),
        ])
        .output()
        .expect("watchman should launch or connect");
    assert!(first.status.success(), "first invocation failed: {first:?}");
    wait_for_socket(&socket);
    wait_for_file(&pidfile);

    let second = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .args([
            "--sockname",
            socket.to_str().unwrap(),
            "--pidfile",
            pidfile.to_str().unwrap(),
            "--logfile",
            logfile.to_str().unwrap(),
            "--statefile",
            statefile.to_str().unwrap(),
        ])
        .output()
        .expect("watchman should reconnect when daemon already running");
    assert!(
        second.status.success(),
        "second invocation should reconnect instead of failing: {second:?}"
    );
    assert!(
        second.stdout.is_empty(),
        "null command should not emit stdout: {:?}",
        String::from_utf8_lossy(&second.stdout)
    );

    send_shutdown_server(&socket);
    wait_for_absence(&socket);
    wait_for_absence(&pidfile);

    if let Some(value) = previous_runtime_dir {
        std::env::set_var("XDG_RUNTIME_DIR", value);
    } else {
        std::env::remove_var("XDG_RUNTIME_DIR");
    }

    let _ = std::fs::remove_file(&logfile);
    let _ = std::fs::remove_file(&statefile);
    let _ = std::fs::remove_dir_all(&runtime_dir);
    signals::reset_stop_state_for_test();
}

#[test]
fn sigterm_and_sigint_share_stop_state() {
    let _guard = lifecycle_test_lock();
    signals::reset_stop_state_for_test();
    signals::handle_signal_for_test(libc::SIGTERM);
    assert!(signals::should_stop());

    signals::reset_stop_state_for_test();
    signals::handle_signal_for_test(libc::SIGINT);
    assert!(signals::should_stop());

    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn shutdown_server_cleans_runtime_artifacts() {
    let _guard = lifecycle_test_lock();
    signals::reset_stop_state_for_test();
    let socket = unique_path("shutdown.sock");
    let pidfile = unique_path("shutdown.pid");
    let args = Args {
        foreground: true,
        inetd: false,
        no_site_spawner: false,
        unix_listener_path: socket.clone(),
        named_pipe_path: None,
        logfile: None,
        log_level: None,
        verbose: false,
        statefile: None,
        no_save_state: false,
        pidfile: Some(pidfile.clone()),
    };

    let handle = std::thread::spawn(move || run_foreground(args));

    wait_for_socket(&socket);
    send_shutdown_server(&socket);

    handle
        .join()
        .expect("foreground thread join should succeed")
        .expect("foreground run should shut down cleanly");

    wait_for_absence(&socket);
    wait_for_absence(&pidfile);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn foreground_owner_only_startup_accepts_real_client_request() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    signals::reset_stop_state_for_test();

    let socket = unique_path("foreground-owner-only.sock");
    let pidfile = unique_path("foreground-owner-only.pid");
    let args = socket_args(socket.clone(), pidfile.clone());
    let handle = std::thread::spawn(move || run_foreground(args));

    wait_for_socket(&socket);
    let directory = std::fs::metadata(socket.parent().unwrap()).unwrap();
    let socket_metadata = std::fs::metadata(&socket).unwrap();
    assert_eq!(directory.uid(), Uid::effective().as_raw());
    assert_eq!(directory.mode() & 0o7777, 0o2700);
    assert_eq!(socket_metadata.uid(), Uid::effective().as_raw());
    assert_eq!(socket_metadata.mode() & 0o777, 0o600);

    let response = send_json_request(&socket, &json!(["get-sockname"]));
    assert_eq!(response["sockname"], json!(socket.display().to_string()));

    send_shutdown_server(&socket);
    handle
        .join()
        .expect("foreground thread join should succeed")
        .expect("foreground run should shut down cleanly");

    wait_for_absence(&socket);
    wait_for_absence(&pidfile);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn sigterm_allows_socket_rebind() {
    let _guard = lifecycle_test_lock();
    signals::reset_stop_state_for_test();
    let socket = unique_path("sigterm.sock");
    let pidfile = unique_path("sigterm.pid");
    let args = Args {
        foreground: true,
        inetd: false,
        no_site_spawner: false,
        unix_listener_path: socket.clone(),
        named_pipe_path: None,
        logfile: None,
        log_level: None,
        verbose: false,
        statefile: None,
        no_save_state: false,
        pidfile: Some(pidfile.clone()),
    };

    let handle = std::thread::spawn(move || run_foreground(args));
    wait_for_socket(&socket);

    signals::handle_signal_for_test(libc::SIGTERM);
    handle
        .join()
        .expect("foreground thread join should succeed")
        .expect("foreground run should shut down cleanly");

    let rebound = UnixStream::connect(&socket);
    assert!(rebound.is_err(), "server should no longer be accepting");

    let second_args = Args {
        foreground: true,
        inetd: false,
        no_site_spawner: false,
        unix_listener_path: socket.clone(),
        named_pipe_path: None,
        logfile: None,
        log_level: None,
        verbose: false,
        statefile: None,
        no_save_state: false,
        pidfile: Some(pidfile.clone()),
    };
    std::env::set_var("WATCHMAN_RUST_EXIT_AFTER_BIND", "1");
    run_foreground(second_args).expect("socket path should be reusable after sigterm cleanup");
    std::env::remove_var("WATCHMAN_RUST_EXIT_AFTER_BIND");

    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_file(&pidfile);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn daemon_round_trips_bser_v1_requests_on_one_connection() {
    const GET_PID_V1_REQUEST: &[u8] =
        b"\x00\x01\x05\x0d\x00\x00\x00\x00\x03\x01\x02\x03\x07get-pid";

    let _guard = lifecycle_test_lock();
    signals::reset_stop_state_for_test();
    let socket = unique_path("bser-v1.sock");
    let pidfile = unique_path("bser-v1.pid");
    let args = Args {
        foreground: true,
        inetd: false,
        no_site_spawner: false,
        unix_listener_path: socket.clone(),
        named_pipe_path: None,
        logfile: None,
        log_level: None,
        verbose: false,
        statefile: None,
        no_save_state: false,
        pidfile: Some(pidfile.clone()),
    };

    let handle = std::thread::spawn(move || run_foreground(args));
    wait_for_socket(&socket);

    let mut stream = UnixStream::connect(&socket).expect("should connect to daemon socket");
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
    handle
        .join()
        .expect("foreground thread join should succeed")
        .expect("foreground run should shut down cleanly");

    wait_for_absence(&socket);
    wait_for_absence(&pidfile);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn daemon_rejects_invalid_json_subscriptions_without_cross_client_delivery() {
    let _guard = lifecycle_test_lock();
    signals::reset_stop_state_for_test();
    let socket = unique_path("subscription-validation-json.sock");
    let pidfile = unique_path("subscription-validation-json.pid");
    let root = unique_path("subscription-validation-json-root");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    std::fs::write(root.join("tracked.txt"), b"tracked").unwrap();

    let args = socket_args(socket.clone(), pidfile.clone());
    let handle = std::thread::spawn(move || run_foreground(args));
    wait_for_socket(&socket);

    let mut primary = UnixStream::connect(&socket).expect("primary JSON client should connect");
    let mut independent =
        UnixStream::connect(&socket).expect("independent JSON client should connect");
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
    assert_no_json_stream_response(&mut primary);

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
    assert_no_json_stream_response(&mut independent);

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
    send_shutdown_server(&socket);
    handle
        .join()
        .expect("foreground thread join should succeed")
        .expect("foreground run should shut down cleanly");
    wait_for_absence(&socket);
    wait_for_absence(&pidfile);
    let _ = std::fs::remove_dir_all(&root);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn daemon_trigger_dispatch_waits_for_configured_settle_period() {
    let _guard = lifecycle_test_lock();
    signals::reset_stop_state_for_test();
    let socket = unique_path("trigger-settle.sock");
    let pidfile = unique_path("trigger-settle.pid");
    let root = unique_path("trigger-settle-root");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".watchmanconfig"), br#"{"settle":800}"#).unwrap();
    std::fs::write(root.join("tracked.txt"), b"tracked").unwrap();

    let marker = unique_path("trigger-settle-marker.txt");
    let script = unique_path("trigger-settle.sh");
    std::fs::write(
        &script,
        format!("#!/bin/sh\nprintf 'run\\n' >> '{}'\n", marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let args = socket_args(socket.clone(), pidfile.clone());
    let handle = std::thread::spawn(move || run_foreground(args));
    wait_for_socket(&socket);

    let mut client = UnixStream::connect(&socket).expect("should connect to daemon socket");
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("stream timeout should be configurable");

    write_json_stream_request(&mut client, &json!(["watch", root.clone()]));
    let watch = read_json_stream_response(&mut client);
    assert!(watch["watch"].is_string(), "watch response: {watch}");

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
    wait_for_file(&marker);
    std::fs::remove_file(&marker).unwrap();

    // Writing `a.txt` starts the configured quiet window. While the trigger
    // work is pending, an independent client must still be served promptly and
    // the trigger must not have fired yet.
    std::fs::write(root.join("a.txt"), b"a").unwrap();
    let probe_start = std::time::Instant::now();
    let mut healthy = UnixStream::connect(&socket).expect("independent client should connect");
    healthy
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("healthy stream timeout should be configurable");
    write_json_stream_request(&mut healthy, &json!(["get-pid"]));
    let healthy_response = read_json_stream_response(&mut healthy);
    let probe_elapsed = probe_start.elapsed();
    assert!(
        healthy_response["pid"].is_number(),
        "independent client response: {healthy_response}"
    );
    assert!(
        probe_elapsed < Duration::from_millis(600),
        "an independent client must be served while trigger work is pending, waited {probe_elapsed:?}"
    );
    assert!(
        !marker.exists(),
        "the healthy probe must complete before the configured quiet window elapses"
    );
    drop(healthy);

    // Place the second event about 500ms after the first regardless of how long
    // the healthy probe took, so a later event genuinely restarts the quiet
    // period rather than letting the first event's window elapse.
    std::thread::sleep(Duration::from_millis(500).saturating_sub(probe_elapsed));
    std::fs::write(root.join("b.txt"), b"b").unwrap();
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        !marker.exists(),
        "a later watcher event must restart the configured settle period"
    );

    let fired = (0..200).any(|_| {
        if marker.exists() {
            true
        } else {
            std::thread::sleep(Duration::from_millis(25));
            false
        }
    });
    assert!(fired, "trigger did not run after the settle period elapsed");

    send_shutdown_server(&socket);
    handle
        .join()
        .expect("foreground thread join should succeed")
        .expect("foreground run should shut down cleanly");
    let _ = std::fs::remove_file(&script);
    let _ = std::fs::remove_file(&marker);
    let _ = std::fs::remove_dir_all(&root);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn daemon_preserves_v2_capabilities_for_success_error_and_delayed_unilateral() {
    let _guard = lifecycle_test_lock();
    signals::reset_stop_state_for_test();
    let socket = unique_path("bser-v2-capabilities.sock");
    let pidfile = unique_path("bser-v2-capabilities.pid");
    let root = unique_path("bser-v2-capabilities-root");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    let args = Args {
        foreground: true,
        inetd: false,
        no_site_spawner: false,
        unix_listener_path: socket.clone(),
        named_pipe_path: None,
        logfile: None,
        log_level: None,
        verbose: false,
        statefile: None,
        no_save_state: true,
        pidfile: Some(pidfile.clone()),
    };

    let handle = std::thread::spawn(move || run_foreground(args));
    wait_for_socket(&socket);

    for capabilities in 0..=3 {
        let mut stream = UnixStream::connect(&socket).expect("should connect to daemon socket");
        stream
            .set_read_timeout(Some(Duration::from_millis(100)))
            .expect("stream timeout should be configurable");

        write_v2_request(&mut stream, capabilities, &json!(["watch-project", root]));
        let watch = decode_v2_frame(&read_bser_frame_with_timeout(
            &mut stream,
            Duration::from_secs(2),
        ));
        assert_v2_header_and_string_contract(
            &watch,
            capabilities,
            expected_normal_string_kind(capabilities),
        );

        write_v2_request(&mut stream, capabilities, &json!(["version"]));
        let success = decode_v2_frame(&read_bser_frame_with_timeout(
            &mut stream,
            Duration::from_secs(2),
        ));
        assert_v2_header_and_string_contract(
            &success,
            capabilities,
            expected_normal_string_kind(capabilities),
        );
        assert!(success.value.object_field(b"version").is_some());

        write_v2_request(
            &mut stream,
            capabilities,
            &json!(["command-that-does-not-exist"]),
        );
        let error = decode_v2_frame(&read_bser_frame_with_timeout(
            &mut stream,
            Duration::from_secs(2),
        ));
        assert_v2_header_and_string_contract(
            &error,
            capabilities,
            expected_error_string_kind(capabilities),
        );
        assert!(error.value.object_field(b"error").is_some());

        let subscription = format!("capability-{capabilities}");
        write_v2_request(
            &mut stream,
            capabilities,
            &json!(["subscribe", root, subscription, {
                "fields": ["name"],
                "expression": ["unknown"]
            }]),
        );
        let invalid_subscribe = decode_v2_frame(&read_bser_frame_with_timeout(
            &mut stream,
            Duration::from_secs(2),
        ));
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

        write_v2_request(
            &mut stream,
            capabilities,
            &json!(["subscribe", root, subscription, {"fields": ["name"]}]),
        );
        let subscribe_ack = decode_v2_frame(&read_bser_frame_with_timeout(
            &mut stream,
            Duration::from_secs(2),
        ));
        assert_v2_header_and_string_contract(
            &subscribe_ack,
            capabilities,
            expected_normal_string_kind(capabilities),
        );
        let initial = decode_v2_frame(&read_bser_frame_with_timeout(
            &mut stream,
            Duration::from_secs(2),
        ));
        assert_v2_header_and_string_contract(
            &initial,
            capabilities,
            expected_normal_string_kind(capabilities),
        );

        write_v2_request(&mut stream, capabilities, &json!(["debug-recrawl", root]));
        let recrawl_ack = decode_v2_frame(&read_bser_frame_with_timeout(
            &mut stream,
            Duration::from_secs(2),
        ));
        assert_v2_header_and_string_contract(
            &recrawl_ack,
            capabilities,
            expected_normal_string_kind(capabilities),
        );
        let delayed = decode_v2_frame(&read_bser_frame_with_timeout(
            &mut stream,
            Duration::from_secs(5),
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

    send_shutdown_server(&socket);
    handle
        .join()
        .expect("foreground thread join should succeed")
        .expect("foreground run should shut down cleanly");
    wait_for_absence(&socket);
    wait_for_absence(&pidfile);
    let _ = std::fs::remove_dir_all(&root);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn foreground_daemon_subscription_recovery_converges_client_tree() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("subscription recovery runtime should build")
        .block_on(async {
            let socket = unique_path("subscription-recovery.sock");
            let pidfile = unique_path("subscription-recovery.pid");
            let root = unique_path("subscription-recovery-root");
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(root.join("before.txt"), b"before").unwrap();
            std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

            let args = socket_args(socket.clone(), pidfile.clone());
            let handle = std::thread::spawn(move || run_foreground(args));
            wait_for_socket(&socket);

            let client = Connector::new()
                .unix_domain_socket(&socket)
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
            send_shutdown_server(&socket);
            handle
                .join()
                .expect("foreground thread join should succeed")
                .expect("foreground run should shut down cleanly");
            wait_for_absence(&socket);
            wait_for_absence(&pidfile);
            let _ = std::fs::remove_dir_all(&root);
            signals::reset_stop_state_for_test();
        });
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
fn independent_v1_decoder_parses_string_payloads_and_rejects_unicode_opcodes() {
    let valid = b"\x00\x01\x05\x11\x00\x00\x00\x01\x03\x01\x02\x03\x07payload\x02\x03\x01\x0d";
    let (_, _, value) = decode_independent_bser_frame(valid).unwrap();
    let IndependentBserValue::String(payload) = value.object_field(b"payload").unwrap() else {
        panic!("payload should be a string");
    };
    assert_eq!(payload.kind, IndependentBserStringKind::Byte);
    assert_eq!(payload.bytes, [0x0d]);

    let mut unicode = valid.to_vec();
    unicode[20] = 0x0d;
    assert!(decode_independent_bser_frame(&unicode).is_err());
}

#[cfg(unix)]
#[test]
fn oversized_daemon_peer_is_rejected_without_affecting_valid_peer() {
    let _guard = lifecycle_test_lock();
    signals::reset_stop_state_for_test();
    let socket = unique_path("bounded-request.sock");
    let pidfile = unique_path("bounded-request.pid");
    let args = Args {
        foreground: true,
        inetd: false,
        no_site_spawner: false,
        unix_listener_path: socket.clone(),
        named_pipe_path: None,
        logfile: None,
        log_level: None,
        verbose: false,
        statefile: None,
        no_save_state: false,
        pidfile: Some(pidfile.clone()),
    };

    let handle = std::thread::spawn(move || run_foreground(args));
    wait_for_socket(&socket);

    let mut oversized = UnixStream::connect(&socket).expect("should connect to daemon socket");
    oversized
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("stream timeout should be configurable");
    let mut frame = vec![0, 2, 0, 0, 0, 0, 0x05];
    frame.extend_from_slice(&(serde_bser::frame::MAX_FRAME_BYTES as i32).to_le_bytes());
    oversized
        .write_all(&frame)
        .expect("oversized declaration write should succeed");

    let mut probe = [0; 1];
    assert_eq!(
        oversized
            .read(&mut probe)
            .expect("oversized peer should be closed"),
        0
    );

    let response = send_json_request(&socket, &json!(["get-pid"]));
    assert!(response["pid"].as_u64().is_some());

    send_shutdown_server(&socket);
    handle
        .join()
        .expect("foreground thread join should succeed")
        .expect("foreground run should shut down cleanly");

    wait_for_absence(&socket);
    wait_for_absence(&pidfile);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn sighup_does_not_stop_foreground_daemon() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    signals::reset_stop_state_for_test();
    signals::reset_reload_state_for_test();

    let socket = unique_path("sighup.sock");
    let pidfile = unique_path("sighup.pid");
    let config = unique_path("sighup.json");
    std::fs::write(&config, b"{}\n").unwrap();

    let previous_config = std::env::var_os("WATCHMAN_CONFIG_FILE");
    std::env::set_var("WATCHMAN_CONFIG_FILE", &config);

    let args = Args {
        foreground: true,
        inetd: false,
        no_site_spawner: false,
        unix_listener_path: socket.clone(),
        named_pipe_path: None,
        logfile: None,
        log_level: None,
        verbose: false,
        statefile: None,
        no_save_state: false,
        pidfile: Some(pidfile.clone()),
    };

    let handle = std::thread::spawn(move || run_foreground(args));
    wait_for_socket(&socket);

    signals::handle_signal_for_test(libc::SIGHUP);
    assert!(signals::should_reload());
    assert!(!signals::should_stop());

    let mut stream =
        UnixStream::connect(&socket).expect("daemon should remain available after sighup");
    stream
        .write_all(b"[\"get-pid\"]\n")
        .expect("get-pid write should succeed after sighup");
    let mut response = vec![0_u8; 4096];
    let read = stream
        .read(&mut response)
        .expect("get-pid read should succeed after sighup");
    let text = String::from_utf8_lossy(&response[..read]);
    assert!(text.contains("\"pid\""), "unexpected response: {text}");

    send_shutdown_server(&socket);
    handle
        .join()
        .expect("foreground thread join should succeed")
        .expect("foreground run should shut down cleanly");

    wait_for_absence(&socket);
    wait_for_absence(&pidfile);
    if let Some(value) = previous_config {
        std::env::set_var("WATCHMAN_CONFIG_FILE", value);
    } else {
        std::env::remove_var("WATCHMAN_CONFIG_FILE");
    }
    let _ = watchman::config::reload_global_config();
    signals::reset_reload_state_for_test();
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
fn wait_for_socket(path: &std::path::Path) {
    for _ in 0..80 {
        if path.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("socket did not appear before timeout: {}", path.display());
}

#[cfg(unix)]
fn wait_for_absence(path: &std::path::Path) {
    for _ in 0..80 {
        if !path.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("path was not removed before timeout: {}", path.display());
}

#[cfg(unix)]
fn wait_for_file(path: &std::path::Path) {
    for _ in 0..80 {
        if path.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("file did not appear before timeout: {}", path.display());
}

#[cfg(unix)]
fn send_shutdown_server(path: &std::path::Path) {
    let mut stream = UnixStream::connect(path).expect("should connect to daemon socket");
    stream
        .write_all(b"[\"shutdown-server\"]\n")
        .expect("shutdown command write should succeed");

    let mut response = vec![0_u8; 4096];
    if let Ok(n) = stream.read(&mut response) {
        let text = String::from_utf8_lossy(&response[..n]);
        assert!(text.contains("\"shutdown-server\""));
    }
}

#[cfg(unix)]
fn send_json_request(path: &std::path::Path, request: &serde_json::Value) -> serde_json::Value {
    let mut stream = UnixStream::connect(path).expect("should connect to daemon socket");
    let mut payload = serde_json::to_vec(request).expect("request should serialize");
    payload.push(b'\n');
    stream
        .write_all(&payload)
        .expect("request write should succeed");

    let mut response = vec![0_u8; 4096];
    let n = stream
        .read(&mut response)
        .expect("request read should succeed");
    serde_json::from_slice(&response[..n]).expect("response should be valid json")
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
    let mut response = Vec::new();
    loop {
        let mut byte = [0_u8; 1];
        stream
            .read_exact(&mut byte)
            .expect("JSON response read should succeed");
        response.push(byte[0]);
        if byte[0] == b'\n' {
            return serde_json::from_slice(&response).expect("response should be valid JSON");
        }
    }
}

#[cfg(unix)]
fn assert_no_json_stream_response(stream: &mut UnixStream) {
    stream
        .set_read_timeout(Some(Duration::from_millis(150)))
        .unwrap();
    let mut byte = [0_u8; 1];
    let result = stream.read(&mut byte);
    assert!(
        matches!(
            result,
            Err(ref error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                )
        ),
        "invalid subscription produced an unexpected response: {result:?}"
    );
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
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
    read_bser_frame_with_timeout(stream, Duration::from_secs(2))
}

#[cfg(unix)]
fn read_bser_frame_with_timeout(stream: &mut UnixStream, timeout: Duration) -> Vec<u8> {
    let deadline = std::time::Instant::now() + timeout;
    let mut frame = Vec::new();
    loop {
        let mut byte = [0; 1];
        let read = match stream.read(&mut byte) {
            Ok(read) => read,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) && std::time::Instant::now() < deadline =>
            {
                continue;
            }
            Err(error) => panic!("frame read should succeed: {error}"),
        };
        assert!(read > 0, "daemon closed connection mid-frame");
        frame.push(byte[0]);
        if let Some(expected_len) = bser_frame_len(&frame) {
            while frame.len() < expected_len {
                let mut chunk = vec![0; expected_len - frame.len()];
                let read = match stream.read(&mut chunk) {
                    Ok(read) => read,
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) && std::time::Instant::now() < deadline =>
                    {
                        continue;
                    }
                    Err(error) => panic!("frame read should succeed: {error}"),
                };
                assert!(
                    read > 0,
                    "daemon closed connection before full frame arrived"
                );
                frame.extend_from_slice(&chunk[..read]);
            }
            return frame;
        }
    }
}

#[cfg(unix)]
fn bser_frame_len(buffer: &[u8]) -> Option<usize> {
    serde_bser::frame::parse_frame_length(buffer)
        .unwrap_or_else(|error| panic!("unexpected BSER frame: {error}"))
}

#[cfg(unix)]
fn decode_bser_v1_response(frame: &[u8]) -> IndependentBserValue {
    let (version, capabilities, value) = decode_independent_bser_frame(frame).unwrap();
    assert_eq!(version, 1);
    assert_eq!(capabilities, 0);
    value
}

#[cfg(unix)]
fn assert_independent_sockname_response(
    frame: &[u8],
    socket: &std::path::Path,
    expect_unix_domain_alias: bool,
) {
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
    if expect_unix_domain_alias {
        assert_eq!(
            response
                .object_field(b"unix_domain")
                .and_then(IndependentBserValue::as_text),
            Some(expected.as_str())
        );
    }
}

#[cfg(unix)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum IndependentBserStringKind {
    Byte,
    Utf8,
}

#[cfg(unix)]
#[derive(Debug, Eq, PartialEq)]
struct IndependentBserString {
    kind: IndependentBserStringKind,
    bytes: Vec<u8>,
}

#[cfg(unix)]
#[derive(Debug, PartialEq)]
enum IndependentBserValue {
    Array(Vec<IndependentBserValue>),
    Object(Vec<(IndependentBserString, IndependentBserValue)>),
    String(IndependentBserString),
    Integer(i64),
    Real(f64),
    Bool(bool),
    Null,
}

#[cfg(unix)]
impl IndependentBserValue {
    fn object_field(&self, name: &[u8]) -> Option<&Self> {
        let Self::Object(entries) = self else {
            return None;
        };
        entries
            .iter()
            .find(|(key, _)| key.bytes == name)
            .map(|(_, value)| value)
    }

    fn as_integer(&self) -> Option<i64> {
        match self {
            Self::Integer(value) => Some(*value),
            _ => None,
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(*value),
            _ => None,
        }
    }

    fn as_text(&self) -> Option<&str> {
        match self {
            Self::String(value) => std::str::from_utf8(&value.bytes).ok(),
            _ => None,
        }
    }

    fn value_string_kinds(&self, kinds: &mut Vec<IndependentBserStringKind>) {
        match self {
            Self::Array(values) => {
                for value in values {
                    value.value_string_kinds(kinds);
                }
            }
            Self::Object(entries) => {
                for (_, value) in entries {
                    value.value_string_kinds(kinds);
                }
            }
            Self::String(value) => kinds.push(value.kind),
            Self::Integer(_) | Self::Real(_) | Self::Bool(_) | Self::Null => {}
        }
    }

    fn object_key_kinds(&self, kinds: &mut Vec<IndependentBserStringKind>) {
        match self {
            Self::Array(values) => {
                for value in values {
                    value.object_key_kinds(kinds);
                }
            }
            Self::Object(entries) => {
                for (key, value) in entries {
                    kinds.push(key.kind);
                    value.object_key_kinds(kinds);
                }
            }
            Self::String(_) | Self::Integer(_) | Self::Real(_) | Self::Bool(_) | Self::Null => {}
        }
    }
}

#[cfg(unix)]
struct IndependentBserFrame {
    version: u8,
    capabilities: u32,
    value: IndependentBserValue,
}

#[cfg(unix)]
fn decode_v2_frame(frame: &[u8]) -> IndependentBserFrame {
    let (version, capabilities, value) = decode_independent_bser_frame(frame).unwrap();
    assert_eq!(version, 2);
    IndependentBserFrame {
        version,
        capabilities,
        value,
    }
}

#[cfg(unix)]
fn expected_normal_string_kind(capabilities: u32) -> IndependentBserStringKind {
    if capabilities & 1 != 0 {
        IndependentBserStringKind::Byte
    } else {
        IndependentBserStringKind::Utf8
    }
}

#[cfg(unix)]
fn expected_error_string_kind(capabilities: u32) -> IndependentBserStringKind {
    if capabilities & 3 != 0 {
        IndependentBserStringKind::Byte
    } else {
        IndependentBserStringKind::Utf8
    }
}

#[cfg(unix)]
fn assert_v2_header_and_string_contract(
    frame: &IndependentBserFrame,
    capabilities: u32,
    expected_value_kind: IndependentBserStringKind,
) {
    assert_eq!(frame.version, 2);
    assert_eq!(frame.capabilities, capabilities);

    let mut value_kinds = Vec::new();
    frame.value.value_string_kinds(&mut value_kinds);
    assert!(
        !value_kinds.is_empty(),
        "response should contain a string value"
    );
    assert!(
        value_kinds.iter().all(|kind| *kind == expected_value_kind),
        "unexpected value string kinds: {value_kinds:?}"
    );

    let mut key_kinds = Vec::new();
    frame.value.object_key_kinds(&mut key_kinds);
    assert!(
        key_kinds
            .iter()
            .all(|kind| *kind == IndependentBserStringKind::Byte),
        "object keys must remain byte strings: {key_kinds:?}"
    );
}

#[cfg(unix)]
fn decode_independent_bser_frame(frame: &[u8]) -> Result<(u8, u32, IndependentBserValue), String> {
    let version = match frame.get(..2) {
        Some([0, 1]) => 1,
        Some([0, 2]) => 2,
        Some(header) => return Err(format!("unsupported BSER header: {header:?}")),
        None => return Err("BSER frame is shorter than its magic header".to_string()),
    };
    let (capabilities, length_offset) = if version == 2 {
        let bytes = frame
            .get(2..6)
            .ok_or_else(|| "BSER v2 frame is missing capabilities".to_string())?;
        (u32::from_le_bytes(bytes.try_into().unwrap()), 6)
    } else {
        (0, 2)
    };

    let mut cursor = length_offset;
    let payload_len = read_independent_wire_int(frame, &mut cursor)?;
    let payload_len = usize::try_from(payload_len)
        .map_err(|_| "BSER frame has a negative or overflowing payload length".to_string())?;
    let payload_end = cursor
        .checked_add(payload_len)
        .ok_or_else(|| "BSER frame payload length overflows usize".to_string())?;
    if payload_end != frame.len() {
        return Err(format!(
            "BSER frame length declares {payload_end} bytes but contains {}",
            frame.len()
        ));
    }

    let mut value_cursor = cursor;
    let value = read_independent_value(frame, &mut value_cursor, version == 2)?;
    if value_cursor != payload_end {
        return Err(format!(
            "BSER value ended at {value_cursor}, expected {payload_end}"
        ));
    }
    Ok((version, capabilities, value))
}

#[cfg(unix)]
fn read_independent_value(
    data: &[u8],
    cursor: &mut usize,
    allow_utf8: bool,
) -> Result<IndependentBserValue, String> {
    let opcode = take_independent_bytes(data, cursor, 1)?[0];
    match opcode {
        0x00 => {
            let count = read_independent_count(data, cursor, "array")?;
            let mut values = Vec::new();
            for _ in 0..count {
                values.push(read_independent_value(data, cursor, allow_utf8)?);
            }
            Ok(IndependentBserValue::Array(values))
        }
        0x01 => {
            let count = read_independent_count(data, cursor, "object")?;
            let mut entries = Vec::new();
            for _ in 0..count {
                let key = read_independent_string(data, cursor, allow_utf8, "object key")?;
                let value = read_independent_value(data, cursor, allow_utf8)?;
                entries.push((key, value));
            }
            Ok(IndependentBserValue::Object(entries))
        }
        0x02 => Ok(IndependentBserValue::String(read_independent_string_body(
            data,
            cursor,
            IndependentBserStringKind::Byte,
            "byte string",
        )?)),
        0x03..=0x06 => Ok(IndependentBserValue::Integer(
            read_independent_integer_body(data, cursor, opcode)?,
        )),
        0x07 => {
            let bytes = take_independent_bytes(data, cursor, 8)?;
            let value = f64::from_le_bytes(bytes.try_into().unwrap());
            if !value.is_finite() {
                return Err("BSER real value is not finite".to_string());
            }
            Ok(IndependentBserValue::Real(value))
        }
        0x08 => Ok(IndependentBserValue::Bool(true)),
        0x09 => Ok(IndependentBserValue::Bool(false)),
        0x0a => Ok(IndependentBserValue::Null),
        0x0d if allow_utf8 => Ok(IndependentBserValue::String(read_independent_string_body(
            data,
            cursor,
            IndependentBserStringKind::Utf8,
            "UTF-8 string",
        )?)),
        0x0d => Err("BSER v1 does not allow Unicode-string opcodes".to_string()),
        opcode => Err(format!("unsupported BSER opcode {opcode:#x}")),
    }
}

#[cfg(unix)]
fn read_independent_string(
    data: &[u8],
    cursor: &mut usize,
    allow_utf8: bool,
    label: &str,
) -> Result<IndependentBserString, String> {
    let opcode = take_independent_bytes(data, cursor, 1)?[0];
    let kind = match opcode {
        0x02 => IndependentBserStringKind::Byte,
        0x0d if allow_utf8 => IndependentBserStringKind::Utf8,
        0x0d => return Err("BSER v1 does not allow Unicode-string opcodes".to_string()),
        opcode => return Err(format!("{label} has invalid BSER opcode {opcode:#x}")),
    };
    read_independent_string_body(data, cursor, kind, label)
}

#[cfg(unix)]
fn read_independent_string_body(
    data: &[u8],
    cursor: &mut usize,
    kind: IndependentBserStringKind,
    label: &str,
) -> Result<IndependentBserString, String> {
    let length = read_independent_count(data, cursor, label)?;
    let bytes = take_independent_bytes(data, cursor, length)?.to_vec();
    if kind == IndependentBserStringKind::Utf8 && std::str::from_utf8(&bytes).is_err() {
        return Err(format!("{label} is not valid UTF-8"));
    }
    Ok(IndependentBserString { kind, bytes })
}

#[cfg(unix)]
fn read_independent_count(data: &[u8], cursor: &mut usize, label: &str) -> Result<usize, String> {
    let value = read_independent_wire_int(data, cursor)?;
    usize::try_from(value).map_err(|_| format!("{label} has a negative or overflowing length"))
}

#[cfg(unix)]
fn read_independent_integer_body(
    data: &[u8],
    cursor: &mut usize,
    opcode: u8,
) -> Result<i64, String> {
    let width = match opcode {
        0x03 => 1,
        0x04 => 2,
        0x05 => 4,
        0x06 => 8,
        _ => return Err(format!("invalid integer opcode {opcode:#x}")),
    };
    let bytes = take_independent_bytes(data, cursor, width)?;
    Ok(match opcode {
        0x03 => i8::from_le_bytes([bytes[0]]) as i64,
        0x04 => i16::from_le_bytes(bytes.try_into().unwrap()) as i64,
        0x05 => i32::from_le_bytes(bytes.try_into().unwrap()) as i64,
        0x06 => i64::from_le_bytes(bytes.try_into().unwrap()),
        _ => unreachable!(),
    })
}

#[cfg(unix)]
fn read_independent_wire_int(data: &[u8], cursor: &mut usize) -> Result<i64, String> {
    let opcode = take_independent_bytes(data, cursor, 1)?[0];
    read_independent_integer_body(data, cursor, opcode)
}

#[cfg(unix)]
fn take_independent_bytes<'a>(
    data: &'a [u8],
    cursor: &mut usize,
    length: usize,
) -> Result<&'a [u8], String> {
    let end = cursor
        .checked_add(length)
        .ok_or_else(|| "BSER value offset overflows usize".to_string())?;
    let bytes = data
        .get(*cursor..end)
        .ok_or_else(|| "BSER value is truncated".to_string())?;
    *cursor = end;
    Ok(bytes)
}
