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
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(any(unix, windows))]
use std::process::Command;
#[cfg(unix)]
use std::process::Stdio;
#[cfg(unix)]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
#[cfg(unix)]
use std::time::Duration;

pub mod byte_paths;
pub mod common;

#[cfg(unix)]
use common::{
    IndependentBserString, IndependentBserStringKind, IndependentBserValue,
    assert_v2_header_and_string_contract, decode_independent_bser_frame, decode_v2_frame,
    expected_error_string_kind, expected_normal_string_kind,
};

use watchman::args::Args;
use watchman::daemon::{run_foreground, spawn_background};
#[cfg(unix)]
use watchman::pdu::SubscribeRequest;
#[cfg(unix)]
use watchman::process_lock::{ProcessLock, read_pidfile};
use watchman::signals;
#[cfg(unix)]
use watchman::socket_perms::ensure_runtime_directory;
#[cfg(unix)]
use watchman::{CanonicalPath, Connector, SubscriptionData};

#[cfg(any(unix, windows))]
#[test]
fn binary_help_advertises_client_request_interface() {
    let output = Command::new(env!("CARGO_BIN_EXE_watchman"))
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
    assert!(output.stderr.is_empty());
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

// Darwin caps Unix socket paths at SUN_LEN, and the default TMPDIR is already
// long. Keep the shared fixture root and per-fixture leaf compact so every
// derived socket, pidfile, and discovery path stays well under the limit.
#[cfg(unix)]
const FIXTURE_ROOT_PREFIX: &str = "wm";
#[cfg(unix)]
const FIXTURE_SLUG_LEN: usize = 8;

#[cfg(unix)]
fn fixture_slug(name: &str) -> String {
    let slug: String = name
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .take(FIXTURE_SLUG_LEN)
        .collect();
    if slug.is_empty() {
        "fixture".to_string()
    } else {
        slug
    }
}

#[cfg(unix)]
fn unique_path(name: &str) -> PathBuf {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    static RUNTIME_DIR: OnceLock<PathBuf> = OnceLock::new();
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let base = RUNTIME_DIR.get_or_init(|| {
        let base =
            std::env::temp_dir().join(format!("{FIXTURE_ROOT_PREFIX}-{}", std::process::id()));
        #[cfg(unix)]
        ensure_runtime_directory(&base, Uid::effective()).unwrap();
        #[cfg(not(unix))]
        std::fs::create_dir_all(&base).unwrap();
        base
    });
    base.join(format!("{}-{id}", fixture_slug(name)))
}

fn lifecycle_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|err| err.into_inner())
}

#[cfg(unix)]
#[test]
fn second_lock_attempt_fails() {
    let path = unique_path("lock");
    let _first = ProcessLock::try_acquire(&path).expect("first lock should succeed");
    let second = ProcessLock::try_acquire(&path);
    assert!(second.is_err(), "second lock attempt should fail");
}

#[cfg(unix)]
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

#[cfg(unix)]
#[test]
fn foreground_mode_writes_pid() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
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

#[cfg(unix)]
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
    let _runtime_guard = EnvVarGuard::set("XDG_RUNTIME_DIR", &runtime_dir);

    let socket = unique_path("inetd.sock");
    let pidfile = unique_path("inetd.pid");
    let logfile = unique_path("inetd.log");
    let statefile = unique_path("inetd.state");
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
    assert_eq!(
        std::fs::metadata(&socket)
            .expect("inetd socket metadata should be available")
            .mode()
            & 0o777,
        0o600,
        "inetd listener should have owner-only permissions before handoff"
    );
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

    let mut stream = connect_unix_stream(&socket);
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

    let mut stream = connect_unix_stream(&socket);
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
fn background_binary_writes_default_log_next_to_selected_statefile() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let runtime_dir = secure_runtime_dir("background-default-log");
    let socket = runtime_dir.join("watchman.sock");
    let pidfile = runtime_dir.join("watchman.pid");
    let statefile = runtime_dir.join("selected-state.json");
    let logfile = statefile.with_extension("log");
    let root = runtime_dir.join("watched-root");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    let root = std::fs::canonicalize(root).unwrap();
    let _daemon_cleanup = SpawnedDaemonCleanup::new(socket.clone(), runtime_dir);

    let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .arg(format!("--unix-listener-path={}", socket.display()))
        .arg(format!("--pidfile={}", pidfile.display()))
        .arg(format!("--statefile={}", statefile.display()))
        .status()
        .expect("watchman binary should launch");
    assert!(status.success(), "daemon launcher should exit successfully");

    wait_for_socket(&socket);
    wait_for_file(&pidfile);
    wait_for_file(&logfile);
    let watched = send_json_request(&socket, &json!(["watch", root.clone()]));
    assert_eq!(watched["watch"], json!(root));
    let contents = wait_for_log_entry(&logfile, "crawl");
    assert!(
        contents.contains(&root.display().to_string()),
        "crawl log omitted root {}: {contents}",
        root.display()
    );
    let recrawl = send_json_request(&socket, &json!(["debug-recrawl", root]));
    assert_eq!(recrawl["recrawl"], json!(true));
    let contents = wait_for_log_entry(&logfile, "recrawl started");
    assert!(
        contents.contains("debug-recrawl"),
        "recrawl log omitted its reason: {contents}"
    );
    wait_for_log_entry(&logfile, "client disconnected: peer closed the connection");

    send_shutdown_server(&socket);
    wait_for_absence(&socket);
    wait_for_absence(&pidfile);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn background_log_does_not_alias_log_suffix_statefile() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let runtime_dir = secure_runtime_dir("background-log-suffix-state");
    let socket = runtime_dir.join("watchman.sock");
    let pidfile = runtime_dir.join("watchman.pid");
    let statefile = runtime_dir.join("selected-state.log");
    let logfile = runtime_dir.join("selected-state.log.log");
    let root = runtime_dir.join("watched-root");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    let root = std::fs::canonicalize(root).unwrap();
    let _daemon_cleanup = SpawnedDaemonCleanup::new(socket.clone(), runtime_dir);

    let start = || {
        let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
            .arg(format!("--unix-listener-path={}", socket.display()))
            .arg(format!("--pidfile={}", pidfile.display()))
            .arg(format!("--statefile={}", statefile.display()))
            .status()
            .expect("watchman binary should launch");
        assert!(status.success(), "daemon launcher should exit successfully");
        wait_for_socket(&socket);
        wait_for_file(&pidfile);
    };

    start();
    let watched = send_json_request(&socket, &json!(["watch", root.clone()]));
    assert_eq!(watched["watch"], json!(root));
    send_shutdown_server(&socket);
    wait_for_absence(&socket);
    wait_for_absence(&pidfile);

    let saved_state: serde_json::Value = serde_json::from_slice(
        &std::fs::read(&statefile).expect("watch should persist selected statefile"),
    )
    .expect("default logging must not corrupt the selected statefile");
    assert!(saved_state.is_object());
    wait_for_file(&logfile);

    start();
    let watches = send_json_request(&socket, &json!(["watch-list"]));
    assert_eq!(watches["roots"], json!([root]));
    send_shutdown_server(&socket);
    wait_for_absence(&socket);
    wait_for_absence(&pidfile);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn background_no_save_state_log_suffix_listener_uses_distinct_logfile() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let runtime_dir = secure_runtime_dir("background-log-suffix-listener");
    let socket = runtime_dir.join("watchman.listener.log");
    let pidfile = runtime_dir.join("watchman.pid");
    let logfile = runtime_dir.join("watchman.listener.log.log");
    let _daemon_cleanup = SpawnedDaemonCleanup::new(socket.clone(), runtime_dir);

    let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .arg(format!("--unix-listener-path={}", socket.display()))
        .arg(format!("--pidfile={}", pidfile.display()))
        .arg("--no-save-state")
        .status()
        .expect("watchman binary should launch");
    assert!(status.success(), "daemon launcher should exit successfully");

    wait_for_socket(&socket);
    wait_for_file(&pidfile);
    wait_for_file(&logfile);
    assert!(!socket.with_extension("state").exists());

    send_shutdown_server(&socket);
    wait_for_absence(&socket);
    wait_for_absence(&pidfile);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn background_debug_status_reports_live_health_and_connection_counts() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let runtime_dir = secure_runtime_dir("debug-health");
    let socket = runtime_dir.join("watchman.sock");
    let pidfile = runtime_dir.join("watchman.pid");
    let statefile = runtime_dir.join("watchman.state");
    let logfile = statefile.with_extension("log");
    let root = runtime_dir.join("watched-root");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    for index in 0..20_000 {
        std::fs::write(root.join(format!("file-{index}")), b"x").unwrap();
    }
    let root = std::fs::canonicalize(root).unwrap();
    let _daemon_cleanup = SpawnedDaemonCleanup::new(socket.clone(), runtime_dir);

    let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .arg(format!("--unix-listener-path={}", socket.display()))
        .arg(format!("--pidfile={}", pidfile.display()))
        .arg(format!("--statefile={}", statefile.display()))
        .status()
        .expect("watchman binary should launch");
    assert!(status.success(), "daemon launcher should exit successfully");
    wait_for_socket(&socket);

    let mut idle_diagnostic = connect_unix_stream(&socket);
    idle_diagnostic
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    std::thread::sleep(Duration::from_millis(100));

    let watch_socket = socket.clone();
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

    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    let (during_crawl, mut sampled_lock_hold_ms) = loop {
        let status =
            send_json_request_timeout(&socket, &json!(["debug-status"]), Duration::from_secs(2));
        let root_status = status["roots"].as_array().and_then(|roots| roots.first());
        if root_status.is_some_and(|root| root["crawl_status"] == "crawling") {
            let lock_hold_ms = status["current_global_lock_hold_ms"]
                .as_f64()
                .expect("status should report a numeric current lock hold");
            break (status, lock_hold_ms);
        }
        assert!(
            std::time::Instant::now() < deadline,
            "debug-status never observed initial crawl: {status}"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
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
        sampled_lock_hold_ms = sampled_lock_hold_ms.max(
            status["current_global_lock_hold_ms"]
                .as_f64()
                .expect("status should report a numeric current lock hold"),
        );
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
    let ready =
        send_json_request_timeout(&socket, &json!(["debug-status"]), Duration::from_secs(2));
    assert_eq!(ready["roots"][0]["crawl_status"], json!("idle"));
    assert_eq!(ready["roots"][0]["done_initial"], json!(true));
    assert_eq!(ready["roots"][0]["health"], json!("healthy"));
    assert!(ready["roots"][0]["pending_watcher_events"].is_number());
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let status =
            send_json_request_timeout(&socket, &json!(["debug-status"]), Duration::from_secs(2));
        if status["roots"][0]["pending_watcher_events"] == json!(0) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "watcher event was not reflected in debug-status: {status}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(idle_diagnostic);

    let recrawl_socket = socket.clone();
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
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let status =
            send_json_request_timeout(&socket, &json!(["debug-status"]), Duration::from_secs(2));
        if status["roots"][0]["crawl_status"] == json!("recrawling") {
            assert_eq!(status["roots"][0]["done_initial"], json!(true));
            assert_eq!(status["roots"][0]["health"], json!("degraded"));
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "debug-status never observed recrawl: {status}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        recrawl.join().expect("debug-recrawl client should finish")["recrawl"],
        json!(true)
    );

    let idle_connection = connect_unix_stream(&socket);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let status =
            send_json_request_timeout(&socket, &json!(["debug-status"]), Duration::from_secs(2));
        if status["connections"].as_u64().unwrap_or_default() >= 2 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "idle client was not counted"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(idle_connection);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let status =
            send_json_request_timeout(&socket, &json!(["debug-status"]), Duration::from_secs(2));
        if status["connections"] == json!(1) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "closed idle connection remained counted: {status}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    if sampled_lock_hold_ms >= 100.0 {
        wait_for_log_entry(&logfile, "slow global protocol-state lock hold");
    }
    send_shutdown_server(&socket);
    wait_for_absence(&socket);
    wait_for_absence(&pidfile);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn background_binary_uses_socket_adjacent_log_without_saved_state() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let runtime_dir = secure_runtime_dir("background-no-state-log");
    let socket = runtime_dir.join("watchman.sock");
    let pidfile = runtime_dir.join("watchman.pid");
    let logfile = socket.with_extension("log");
    let _daemon_cleanup = SpawnedDaemonCleanup::new(socket.clone(), runtime_dir);

    let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .arg(format!("--unix-listener-path={}", socket.display()))
        .arg(format!("--pidfile={}", pidfile.display()))
        .arg("--no-save-state")
        .status()
        .expect("watchman binary should launch");
    assert!(status.success(), "daemon launcher should exit successfully");

    wait_for_socket(&socket);
    wait_for_file(&pidfile);
    wait_for_file(&logfile);
    assert!(
        !socket.with_extension("state").exists(),
        "--no-save-state must not create a statefile"
    );

    send_shutdown_server(&socket);
    wait_for_absence(&socket);
    wait_for_absence(&pidfile);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn background_binary_preserves_explicit_logfile_and_off_level() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let runtime_dir = secure_runtime_dir("background-explicit-log");
    let socket = runtime_dir.join("watchman.sock");
    let pidfile = runtime_dir.join("watchman.pid");
    let statefile = runtime_dir.join("selected-state.json");
    let default_logfile = statefile.with_extension("log");
    let logfile = runtime_dir.join("operator.log");
    let root = runtime_dir.join("watched-root");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    let _daemon_cleanup = SpawnedDaemonCleanup::new(socket.clone(), runtime_dir);

    let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .arg(format!("--unix-listener-path={}", socket.display()))
        .arg(format!("--pidfile={}", pidfile.display()))
        .arg(format!("--statefile={}", statefile.display()))
        .arg(format!("--logfile={}", logfile.display()))
        .arg("--log-level=0")
        .status()
        .expect("watchman binary should launch");
    assert!(status.success(), "daemon launcher should exit successfully");

    wait_for_socket(&socket);
    wait_for_file(&pidfile);
    wait_for_file(&logfile);
    let watched = send_json_request(&socket, &json!(["watch", root]));
    assert!(watched.get("error").is_none(), "watch failed: {watched}");

    let contents = std::fs::read_to_string(&logfile).unwrap();
    assert!(
        contents.is_empty(),
        "off level should suppress logs: {contents}"
    );
    assert!(
        !default_logfile.exists(),
        "explicit --logfile must suppress the derived default log"
    );

    send_shutdown_server(&socket);
    wait_for_absence(&socket);
    wait_for_absence(&pidfile);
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
    // The daemon canonicalizes registered roots, so compare against the real
    // path on platforms where the temp directory is a symlink.
    let root = std::fs::canonicalize(&root).unwrap();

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
fn binary_restart_restores_default_statefile_watches_and_triggers() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let runtime_dir = secure_runtime_dir("restart-default-state-runtime");
    let socket = runtime_dir.join("watchman.sock");
    let pidfile = runtime_dir.join("watchman.pid");
    let logfile = runtime_dir.join("watchman.log");
    let statefile = runtime_dir.join("watchman.sock.state");
    let watch_root = runtime_dir.join("watched-root");
    std::fs::create_dir_all(&watch_root).expect("watch root should be created");
    // The daemon canonicalizes registered roots, so compare against the real
    // path on platforms where the temp directory is a symlink.
    let watch_root = std::fs::canonicalize(&watch_root).expect("watch root should canonicalize");
    let _daemon_cleanup = SpawnedDaemonCleanup::new(socket.clone(), runtime_dir);

    let start = || {
        let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
            .arg(format!("--unix-listener-path={}", socket.display()))
            .arg(format!("--pidfile={}", pidfile.display()))
            .arg(format!("--logfile={}", logfile.display()))
            .status()
            .expect("watchman daemon should launch");
        assert!(status.success(), "watchman daemon launch failed: {status}");
        wait_for_socket(&socket);
        wait_for_file(&pidfile);
    };

    start();
    let watched = send_json_request(&socket, &json!(["watch", watch_root]));
    assert_eq!(watched["watch"], json!(watch_root));
    let trigger = send_json_request(
        &socket,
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

    send_shutdown_server(&socket);
    wait_for_absence(&socket);
    wait_for_absence(&pidfile);

    start();
    let watches = send_json_request(&socket, &json!(["watch-list"]));
    assert_eq!(watches["roots"], json!([watch_root]));
    let triggers = send_json_request(&socket, &json!(["trigger-list", watch_root]));
    assert_eq!(triggers["triggers"][0]["name"], json!("restart-persisted"));
    assert_eq!(triggers["triggers"][0]["command"], json!(["echo", "ok"]));

    send_shutdown_server(&socket);
    wait_for_absence(&socket);
    wait_for_absence(&pidfile);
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
fn binary_legacy_trigger_invocation_preserves_end_of_options_separator() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    signals::reset_stop_state_for_test();

    let socket = unique_path("legacy-trigger-cli.sock");
    let pidfile = unique_path("legacy-trigger-cli.pid");
    let logfile = unique_path("legacy-trigger-cli.log");
    let statefile = unique_path("legacy-trigger-cli.state");
    let watch_root = unique_path("legacy-trigger-cli-root");
    std::fs::create_dir_all(&watch_root).unwrap();

    let status = Command::new(env!("CARGO_BIN_EXE_watchman"))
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
        .status()
        .expect("watchman binary should launch");
    assert!(status.success(), "daemon launcher should exit successfully");
    wait_for_socket(&socket);

    let watch = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .args(["--sockname", socket.to_str().unwrap(), "watch"])
        .arg(&watch_root)
        .output()
        .expect("watch request should run");
    assert!(watch.status.success(), "watch request failed: {watch:?}");

    let trigger = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .args([
            "--sockname",
            socket.to_str().unwrap(),
            "trigger",
            watch_root.to_str().unwrap(),
            "legacy",
            "*.rs",
            "--",
            "echo",
            "ok",
        ])
        .output()
        .expect("legacy trigger request should run");
    assert!(
        trigger.status.success(),
        "legacy trigger request failed: {trigger:?}"
    );

    let listed = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .args(["--sockname", socket.to_str().unwrap(), "trigger-list"])
        .arg(&watch_root)
        .output()
        .expect("trigger-list request should run");
    assert!(
        listed.status.success(),
        "trigger-list request failed: {listed:?}"
    );
    let listed: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(listed["triggers"][0]["name"], "legacy");
    assert_eq!(listed["triggers"][0]["command"], json!(["echo", "ok"]));

    send_shutdown_server(&socket);
    wait_for_absence(&socket);
    wait_for_absence(&pidfile);

    let _ = std::fs::remove_file(&logfile);
    let _ = std::fs::remove_file(&statefile);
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

    assert_independent_sockname_response(&output.stdout, &socket);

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

    assert_independent_sockname_response(&output.stdout, &socket);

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
    let mut stdin = child.stdin.take().expect("stdin should be piped");
    stdin
        .write_all(br#"["get-sockname"]"#)
        .expect("stdin request write should succeed");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while child.try_wait().unwrap().is_none() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let finished_without_eof = child.try_wait().unwrap().is_some();
    drop(stdin);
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
    assert!(
        finished_without_eof,
        "CLI waited for stdin EOF before responding"
    );
}

// A v2 response whose metadata contains both a Utf8String and a ByteString that
// spell the same bytes must stay distinguishable through the CLI: JSON keeps the
// explicit `$bytes` tag and BSER re-emits the original opcodes. Adversarial
// marker-prefixed and tag-shaped keys must survive unchanged.
#[cfg(unix)]
#[test]
fn cli_preserves_v2_response_byte_string_provenance() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();

    let run = |name: &str, output_encoding: &str| {
        let socket = unique_path(&format!("cli-value-distinctions-{name}.sock"));
        let root = unique_path(&format!("cli-value-distinctions-{name}-root"));
        std::fs::create_dir_all(&root).unwrap();
        let server = common::spawn_server(&socket, &root, common::WatcherKind::PlatformNative, 1);
        common::wait_for_socket(&socket);

        let output = Command::new(env!("CARGO_BIN_EXE_watchman"))
            .args([
                "--sockname",
                socket.to_str().unwrap(),
                "--server-encoding",
                "bser-v2",
                "--output-encoding",
                output_encoding,
                "value-distinctions",
            ])
            .output()
            .expect("cli run should start");
        assert!(output.status.success(), "cli {name} run failed: {output:?}");
        server.join().expect("fake server should finish");
        let _ = std::fs::remove_dir_all(&root);
        output.stdout
    };

    let json_stdout = run("json", "json");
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

    let bser_stdout = run("bser", "bser-v2");
    let (_, _, response) =
        common::decode_independent_bser_frame(&bser_stdout).expect("bser output should decode");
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
    assert_eq!(response["version"], watchman::PROTOCOL_VERSION);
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

    assert_independent_sockname_response(&output.stdout, &socket);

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

    assert_independent_sockname_response(&output.stdout, &socket);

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
fn binary_cli_request_mode_persistent_streams_live_subscription() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    let runtime = secure_runtime_dir("cli-live-subscription");
    let socket = runtime.join("sock");
    let _cleanup = SpawnedDaemonCleanup::new(socket.clone(), runtime.clone());
    let root = runtime.join("root");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join(".watchmanconfig"), b"{}").unwrap();
    assert!(
        Command::new(env!("CARGO_BIN_EXE_watchman"))
            .arg(format!("--unix-listener-path={}", socket.display()))
            .arg(format!("--pidfile={}", runtime.join("pid").display()))
            .arg(format!("--logfile={}", runtime.join("log").display()))
            .arg(format!("--statefile={}", runtime.join("state").display()))
            .status()
            .unwrap()
            .success()
    );
    wait_for_socket(&socket);
    let mut control = connect_unix_stream(&socket);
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
        let mut child = Command::new(env!("CARGO_BIN_EXE_watchman"))
            .args([
                "-j",
                "--persistent",
                "--no-spawn",
                "--no-pretty",
                "--sockname",
            ])
            .arg(&socket)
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
                    let mut line = String::new();
                    use std::io::BufRead;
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
fn binary_cli_request_mode_returns_after_complete_response_while_socket_stays_open() {
    let _guard = lifecycle_test_lock();

    let cases = [("json", "json"), ("bser", "bser"), ("bser-v2", "bser-v2")];
    let mut servers = Vec::new();
    for (name, encoding) in cases {
        let socket = unique_path(&format!("cli-response-complete-{name}.sock"));
        let listener = UnixListener::bind(&socket).expect("fake server should bind");
        let response = match encoding {
            "json" => [
                serde_json::to_vec(&json!({"complete": true})).unwrap(),
                vec![b'\n'],
            ]
            .concat(),
            "bser" => serde_bser::serialize_v1(Vec::new(), json!({"complete": true}))
                .expect("v1 response should serialize"),
            "bser-v2" => serde_bser::ser::serialize(Vec::new(), json!({"complete": true}))
                .expect("v2 response should serialize"),
            _ => unreachable!(),
        };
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
            std::thread::sleep(Duration::from_millis(20));
            stream
                .write_all(&response[split..])
                .expect("second response fragment should write");
            stream
                .flush()
                .expect("second response fragment should flush");
            // Hold the connection open past the old two-second read timeout.
            std::thread::sleep(Duration::from_millis(2_200));
        });
        servers.push((socket, encoding, server));
    }

    let clients = servers
        .iter()
        .map(|(socket, encoding, _)| {
            let socket = socket.clone();
            let encoding = *encoding;
            std::thread::spawn(move || {
                let started = std::time::Instant::now();
                let output = Command::new(env!("CARGO_BIN_EXE_watchman"))
                    .args(["--no-spawn", "--sockname"])
                    .arg(&socket)
                    .args(["--server-encoding", encoding, "version"])
                    .output()
                    .expect("CLI request should run");
                (encoding, started.elapsed(), output)
            })
        })
        .collect::<Vec<_>>();

    let outputs = clients
        .into_iter()
        .map(|client| client.join().expect("CLI thread should finish"))
        .collect::<Vec<_>>();
    for (socket, _, server) in servers {
        server.join().expect("fake server should finish");
        let _ = std::fs::remove_file(socket);
    }

    for (encoding, elapsed, output) in outputs {
        assert!(
            output.status.success(),
            "{encoding} CLI request failed: {output:?}"
        );
        let response: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("CLI output should be JSON");
        assert_eq!(response["complete"], true);
        assert!(
            elapsed < Duration::from_secs(1),
            "{encoding} CLI request took {elapsed:?} despite a complete response"
        );
    }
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

    assert_independent_sockname_response(&output.stdout, &socket);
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
fn binary_cli_request_auto_spawns_at_watchman_sock_in_clean_environment() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let runtime_dir = secure_runtime_dir("cli-watchman-sock-spawn-runtime");
    let socket = runtime_dir.join("sock");
    let _daemon_cleanup = SpawnedDaemonCleanup::new(socket.clone(), runtime_dir.clone());
    let discovery = runtime_dir
        .join("watchman")
        .join(format!("watchman-{}.sockname", unsafe { libc::geteuid() }));
    let config = runtime_dir.join("watchman.json");
    std::fs::write(&config, b"{}\n").expect("write empty global config");

    let output = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .env_clear()
        .env("XDG_RUNTIME_DIR", &runtime_dir)
        .env("WATCHMAN_CONFIG_FILE", &config)
        .env("WATCHMAN_SOCK", &socket)
        .args(["--output-encoding", "bser-v2", "get-sockname"])
        .output()
        .expect("watchman CLI should launch without PATH discovery");
    assert!(
        output.status.success(),
        "WATCHMAN_SOCK request should auto-spawn successfully: {output:?}"
    );
    assert_independent_sockname_response(&output.stdout, &socket);
    wait_for_socket(&socket);
    wait_for_file(&discovery);
    assert_eq!(
        std::fs::read_to_string(&discovery)
            .expect("spawned daemon should publish discovery")
            .trim(),
        socket.display().to_string()
    );

    send_shutdown_server(&socket);
    wait_for_absence(&socket);
    wait_for_absence(&discovery);
    let _ = std::fs::remove_file(&config);
    cleanup_runtime_dir(&runtime_dir);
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

    assert_independent_sockname_response(&output.stdout, &socket);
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

    assert_independent_sockname_response(&output.stdout, &socket);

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

#[cfg(unix)]
struct EnvVarGuard {
    key: &'static str,
    old: Option<std::ffi::OsString>,
}

#[cfg(unix)]
impl EnvVarGuard {
    fn set<K: AsRef<std::ffi::OsStr>>(key: &'static str, value: K) -> Self {
        let old = std::env::var_os(key);
        std::env::set_var(key, value);
        Self { key, old }
    }
}

#[cfg(unix)]
impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        match self.old.as_ref() {
            Some(value) => std::env::set_var(self.key, value),
            None => std::env::remove_var(self.key),
        }
    }
}

#[cfg(unix)]
struct SpawnedDaemonCleanup {
    socket: PathBuf,
    runtime_dir: PathBuf,
}

#[cfg(unix)]
impl SpawnedDaemonCleanup {
    fn new(socket: PathBuf, runtime_dir: PathBuf) -> Self {
        Self {
            socket,
            runtime_dir,
        }
    }
}

#[cfg(unix)]
impl Drop for SpawnedDaemonCleanup {
    fn drop(&mut self) {
        if let Ok(mut stream) = UnixStream::connect(&self.socket) {
            let _ = stream.write_all(b"[\"shutdown-server\"]\n");
        }
        for _ in 0..80 {
            if !self.socket.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let _ = std::fs::set_permissions(&self.runtime_dir, std::fs::Permissions::from_mode(0o700));
        let _ = std::fs::remove_dir_all(&self.runtime_dir);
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

#[cfg(unix)]
#[test]
fn binary_without_command_spawns_default_daemon_without_output() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let runtime_dir = secure_runtime_dir("cli-null-command-runtime");
    let socket = runtime_dir
        .join("watchman")
        .join(format!("watchman-{}.sock", unsafe { libc::geteuid() }));
    let _daemon_cleanup = SpawnedDaemonCleanup::new(socket.clone(), runtime_dir.clone());
    let discovery = runtime_dir
        .join("watchman")
        .join(format!("watchman-{}.sockname", unsafe { libc::geteuid() }));

    let output = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .env("XDG_RUNTIME_DIR", &runtime_dir)
        .env_remove("WATCHMAN_SOCK")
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
    wait_for_socket(&socket);
    wait_for_file(&discovery);

    send_shutdown_server(&socket);
    wait_for_absence(&socket);
    wait_for_absence(&discovery);
    cleanup_runtime_dir(&runtime_dir);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn binary_logs_malformed_selected_global_config_and_listens() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let runtime_dir = secure_runtime_dir("malformed-global-config-runtime");
    let config = runtime_dir.join("watchman.json");
    let socket = runtime_dir.join("watchman.sock");
    let _daemon_cleanup = SpawnedDaemonCleanup::new(socket.clone(), runtime_dir);
    std::fs::write(&config, b"{\"root_files\":[\".git\",]}\n").unwrap();

    let child = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .env("WATCHMAN_CONFIG_FILE", &config)
        .args(["--foreground", "--sockname", socket.to_str().unwrap()])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("watchman binary should start");

    wait_for_socket(&socket);
    send_shutdown_server(&socket);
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
        !socket.exists(),
        "daemon should remove its listener after shutdown"
    );

    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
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
    let _env_guard = common::env_lock_guard();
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

    let mut stream = connect_unix_stream(&socket);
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

    let mut primary = connect_unix_stream(&socket);
    let mut independent = connect_unix_stream(&socket);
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
    std::fs::write(root.join(".watchmanconfig"), br#"{"settle":4000}"#).unwrap();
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

    let mut client = connect_unix_stream(&socket);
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
    wait_for_file(&marker);
    std::fs::remove_file(&marker).unwrap();

    // Writing `a.txt` starts the configured quiet window. While the trigger
    // work is pending, an independent client must still be served promptly and
    // the trigger must not have fired yet.
    std::fs::write(root.join("a.txt"), b"a").unwrap();
    let probe_start = std::time::Instant::now();
    let mut healthy = connect_unix_stream(&socket);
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
        probe_elapsed < Duration::from_millis(3500),
        "an independent client must be served while trigger work is pending, waited {probe_elapsed:?}"
    );
    assert!(
        !marker.exists(),
        "the healthy probe must complete before the configured quiet window elapses"
    );
    drop(healthy);

    // Place the second event about 2.5s after the first regardless of how long
    // the healthy probe took, so a later event genuinely restarts the quiet
    // period rather than letting the first event's window elapse. If the
    // daemon restarts its quiet timer, the restarted deadline lands near
    // 6.5s; a daemon that does not restart would fire near 4s.
    std::thread::sleep(Duration::from_millis(2500).saturating_sub(probe_start.elapsed()));
    std::fs::write(root.join("b.txt"), b"b").unwrap();
    // Assert inside the gap between the first event's deadline (~4s) and the
    // second event's restarted deadline (~6.5s): only a daemon that restarts
    // the quiet period can still have no marker here. Margins stay wide
    // because watcher delivery may shift the observed deadlines later, which
    // can only widen the gap, never shrink it.
    std::thread::sleep(Duration::from_millis(4500).saturating_sub(probe_start.elapsed()));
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
        let mut stream = connect_unix_stream(&socket);
        stream
            .set_read_timeout(Some(Duration::from_millis(100)))
            .expect("stream timeout should be configurable");

        write_v2_request(&mut stream, capabilities, &json!(["watch-project", root]));
        let watch = decode_v2_frame(&read_bser_frame_with_timeout(
            &mut stream,
            Duration::from_secs(15),
        ));
        assert_v2_header_and_string_contract(
            &watch,
            capabilities,
            expected_normal_string_kind(capabilities),
        );

        write_v2_request(&mut stream, capabilities, &json!(["version"]));
        let success = decode_v2_frame(&read_bser_frame_with_timeout(
            &mut stream,
            Duration::from_secs(15),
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
            Duration::from_secs(15),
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
            Duration::from_secs(15),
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
            Duration::from_secs(15),
        ));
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

// Unix path bytes are opaque: two distinct non-UTF-8 names and a literal
// `\xff` filename must stay three distinct BSER byte strings, and a symlink
// target must come back with its exact bytes.
#[cfg(unix)]
#[test]
fn daemon_carries_byte_path_names_and_symlink_targets_on_the_wire() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let _guard = lifecycle_test_lock();
    signals::reset_stop_state_for_test();
    let socket = unique_path("byte-paths.sock");
    let pidfile = unique_path("byte-paths.pid");
    let root = unique_path("byte-paths-root");
    std::fs::create_dir_all(&root).unwrap();
    // APFS on macOS rejects non-UTF-8 path components with EILSEQ before any
    // product code runs, so this scenario only applies where they exist.
    if !byte_paths::supported(&root) {
        return;
    }
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    std::fs::write(root.join(OsStr::from_bytes(b"bad\xff")), b"a").unwrap();
    std::fs::write(root.join(OsStr::from_bytes(b"bad\xfe")), b"b").unwrap();
    std::fs::write(root.join("bad\\xff"), b"c").unwrap();
    std::os::unix::fs::symlink(OsStr::from_bytes(b"target\xff"), root.join("link_ff")).unwrap();
    std::os::unix::fs::symlink(OsStr::from_bytes(b"target\xfe"), root.join("link_fe")).unwrap();

    let args = socket_args(socket.clone(), pidfile.clone());
    let handle = std::thread::spawn(move || run_foreground(args));
    wait_for_socket(&socket);

    let mut stream = connect_unix_stream(&socket);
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

// A root argument delivered as a BSER byte string carries Unix path bytes that
// are not valid UTF-8; the daemon must resolve it without any lossy conversion.
#[cfg(unix)]
#[test]
fn daemon_accepts_a_byte_string_root_argument_losslessly() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let _guard = lifecycle_test_lock();
    signals::reset_stop_state_for_test();
    let socket = unique_path("byte-root.sock");
    let pidfile = unique_path("byte-root.pid");
    let base = unique_path("byte-root-base");
    std::fs::create_dir_all(&base).unwrap();
    // APFS on macOS rejects non-UTF-8 path components with EILSEQ before any
    // product code runs, so this scenario only applies where they exist.
    if !byte_paths::supported(&base) {
        return;
    }
    let root = base.join(OsStr::from_bytes(b"root\xff"));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    std::fs::write(root.join("tracked.txt"), b"x").unwrap();

    let args = socket_args(socket.clone(), pidfile.clone());
    let handle = std::thread::spawn(move || run_foreground(args));
    wait_for_socket(&socket);

    let mut stream = connect_unix_stream(&socket);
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
    let canonical = std::fs::canonicalize(&root).unwrap();
    assert_eq!(watched.bytes, canonical.as_os_str().as_bytes());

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

    send_shutdown_server(&socket);
    handle
        .join()
        .expect("foreground thread join should succeed")
        .expect("foreground run should shut down cleanly");
    wait_for_absence(&socket);
    wait_for_absence(&pidfile);
    let _ = std::fs::remove_dir_all(&base);
    signals::reset_stop_state_for_test();
}

// A subscription on a non-UTF-8 root must deliver the root and every matching
// file as exact BSER byte strings; a lossy conversion would alias distinct
// names through U+FFFD or fail the response entirely.
#[cfg(unix)]
#[test]
fn daemon_subscription_delivers_exact_byte_paths_and_byte_string_root() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let _guard = lifecycle_test_lock();
    signals::reset_stop_state_for_test();
    let socket = unique_path("byte-subscription.sock");
    let pidfile = unique_path("byte-subscription.pid");
    let base = unique_path("byte-subscription-base");
    std::fs::create_dir_all(&base).unwrap();
    // APFS on macOS rejects non-UTF-8 path components with EILSEQ before any
    // product code runs, so this scenario only applies where they exist.
    if !byte_paths::supported(&base) {
        return;
    }
    let root = base.join(OsStr::from_bytes(b"root\xff"));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    std::fs::write(root.join(OsStr::from_bytes(b"bad\xff")), b"a").unwrap();
    std::fs::write(root.join(OsStr::from_bytes(b"bad\xfe")), b"b").unwrap();
    std::fs::write(root.join("back\\slash"), b"c").unwrap();

    let args = socket_args(socket.clone(), pidfile.clone());
    let handle = std::thread::spawn(move || run_foreground(args));
    wait_for_socket(&socket);

    let mut stream = connect_unix_stream(&socket);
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

    let canonical = std::fs::canonicalize(&root).unwrap();
    let (root_kind, delivered_root) =
        independent_string(unilateral.object_field(b"root").expect("subscription root"));
    assert_eq!(root_kind, IndependentBserStringKind::Byte);
    assert_eq!(delivered_root, canonical.as_os_str().as_bytes());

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

    send_shutdown_server(&socket);
    handle
        .join()
        .expect("foreground thread join should succeed")
        .expect("foreground run should shut down cleanly");
    wait_for_absence(&socket);
    wait_for_absence(&pidfile);
    let _ = std::fs::remove_dir_all(&base);
    signals::reset_stop_state_for_test();
}

// A client object shaped like the internal `$bytes` tag must stay an object
// when it is echoed through state metadata, while a genuine BSER byte string
// keeps the byte-string opcode even when its bytes are valid UTF-8.
#[cfg(unix)]
#[test]
fn daemon_preserves_state_metadata_value_distinctions() {
    use std::os::unix::ffi::OsStrExt;

    let _guard = lifecycle_test_lock();
    signals::reset_stop_state_for_test();
    let socket = unique_path("metadata-distinctions.sock");
    let pidfile = unique_path("metadata-distinctions.pid");
    let root = unique_path("metadata-distinctions-root");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    std::fs::write(root.join("tracked.txt"), b"x").unwrap();

    let args = socket_args(socket.clone(), pidfile.clone());
    let handle = std::thread::spawn(move || run_foreground(args));
    wait_for_socket(&socket);

    let mut stream = connect_unix_stream(&socket);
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
    type BserCase = (
        &'static [u8],
        Option<serde_bser::value::Value>,
        Option<IndependentBserValue>,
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
            Some(serde_bser::value::Value::Object(Default::default())),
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
    let entered = state_request(
        &mut stream,
        true,
        b"state-enter",
        b"v2-byte",
        Some(serde_bser::value::Value::ByteString(
            b"hello".to_vec().into(),
        )),
    );
    assert_eq!(
        entered.object_field(b"metadata").cloned(),
        Some(IndependentBserValue::String(IndependentBserString {
            kind: IndependentBserStringKind::Byte,
            bytes: b"hello".to_vec(),
        }))
    );
    let _ = state_request(&mut stream, true, b"state-leave", b"v2-byte", None);

    let entered = state_request(
        &mut stream,
        true,
        b"state-enter",
        b"v2-text",
        Some(serde_bser::value::Value::Utf8String("hello".to_string())),
    );
    assert_eq!(
        entered.object_field(b"metadata").cloned(),
        Some(IndependentBserValue::String(IndependentBserString {
            kind: IndependentBserStringKind::Utf8,
            bytes: b"hello".to_vec(),
        }))
    );
    let _ = state_request(&mut stream, true, b"state-leave", b"v2-text", None);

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

// JSON has no native byte-string primitive, but its wire responses must still
// keep an explicit byte-string tag distinct from text, and keep missing, null,
// false, empty, and error envelopes distinct.
#[cfg(unix)]
#[test]
fn daemon_preserves_json_value_distinctions() {
    use std::os::unix::ffi::OsStrExt;

    let _guard = lifecycle_test_lock();
    signals::reset_stop_state_for_test();
    let socket = unique_path("json-distinctions.sock");
    let pidfile = unique_path("json-distinctions.pid");
    let root = unique_path("json-distinctions-root");
    std::fs::create_dir_all(&root).unwrap();
    // APFS on macOS rejects non-UTF-8 path components with EILSEQ before any
    // product code runs, so this scenario only applies where they exist.
    if !byte_paths::supported(&root) {
        return;
    }
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    std::fs::write(root.join("text.txt"), b"x").unwrap();
    std::fs::write(root.join(std::ffi::OsStr::from_bytes(b"bad\xff")), b"y").unwrap();

    let args = socket_args(socket.clone(), pidfile.clone());
    let handle = std::thread::spawn(move || run_foreground(args));
    wait_for_socket(&socket);

    let mut stream = connect_unix_stream(&socket);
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
    assert!(
        names.contains(&json!({"$bytes": [98, 97, 100, 255]})),
        "byte name missing: {names:?}"
    );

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

// The independent Rust client decodes the daemon's response without going
// through the daemon-internal JSON flow, so it must observe text and byte
// strings as different value variants and keep metadata missing/null/byte
// distinct.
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
                SubscriptionData::FilesChanged(_) => continue,
                SubscriptionData::StateEnter {
                    state_name: name,
                    metadata,
                } if entering && name == state_name => return metadata,
                SubscriptionData::StateLeave {
                    state_name: name,
                    metadata,
                } if !entering && name == state_name => return metadata,
                _ => continue,
            }
        }
    }

    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime should build")
        .block_on(async {
            let socket = unique_path("independent-distinctions.sock");
            let pidfile = unique_path("independent-distinctions.pid");
            let sub_root = unique_path("independent-distinctions-sub");
            std::fs::create_dir_all(&sub_root).unwrap();
            std::fs::write(sub_root.join(".watchmanconfig"), b"{}\n").unwrap();
            std::fs::write(sub_root.join("tracked.txt"), b"z").unwrap();

            let args = socket_args(socket.clone(), pidfile.clone());
            let handle = std::thread::spawn(move || run_foreground(args));
            wait_for_socket(&socket);

            let client = Connector::new()
                .unix_domain_socket(&socket)
                .connect()
                .await
                .unwrap();
            let resolved_sub = client
                .resolve_root(CanonicalPath::canonicalize(&sub_root).unwrap())
                .await
                .unwrap();

            let (mut subscription, _) = client
                .subscribe::<NameOnly>(
                    &resolved_sub,
                    SubscribeRequest {
                        fields: vec!["name"],
                        defer: vec!["byte", "text", "missing", "object"],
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
                (
                    "object",
                    Some(watchman::Value::Object(std::collections::HashMap::from([
                        (
                            "$bytes".to_string(),
                            watchman::Value::Array(vec![watchman::Value::Integer(255)]),
                        ),
                    ]))),
                ),
            ];
            for (state, metadata) in cases {
                client
                    .state_enter(&resolved_sub, state, SyncTimeout::Default, metadata.clone())
                    .await
                    .unwrap();
                assert_eq!(
                    read_state_metadata(&mut subscription, state, true).await,
                    metadata,
                    "state {state}"
                );
                client
                    .state_leave(&resolved_sub, state, SyncTimeout::Default, None)
                    .await
                    .unwrap();
                let _ = read_state_metadata(&mut subscription, state, false).await;
            }

            subscription.cancel().await.unwrap();
            drop(client);
            send_shutdown_server(&socket);
            handle
                .join()
                .expect("foreground thread join should succeed")
                .expect("foreground run should shut down cleanly");
            wait_for_absence(&socket);
            wait_for_absence(&pidfile);
            let _ = std::fs::remove_dir_all(&sub_root);
            signals::reset_stop_state_for_test();
        });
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

    let mut oversized = connect_unix_stream(&socket);
    oversized
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("stream timeout should be configurable");
    let mut frame = vec![0, 2, 0, 0, 0, 0, 0x05];
    frame.extend_from_slice(&(serde_bser::frame::MAX_FRAME_BYTES as i32).to_le_bytes());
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
                ) && std::time::Instant::now() < oversized_deadline =>
            {
                continue;
            }
            Err(error) => panic!("oversized peer should be closed: {error}"),
        }
    }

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

    let mut stream = connect_unix_stream(&socket);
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
    for _ in 0..400 {
        if path.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("socket did not appear before timeout: {}", path.display());
}

#[cfg(unix)]
fn connect_unix_stream(path: &std::path::Path) -> UnixStream {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut last_error = None;
    while std::time::Instant::now() < deadline {
        match UnixStream::connect(path) {
            Ok(stream) => return stream,
            Err(error) => last_error = Some(error),
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!(
        "daemon socket did not accept connections before timeout: {} ({last_error:?})",
        path.display()
    );
}

#[cfg(unix)]
fn wait_for_absence(path: &std::path::Path) {
    for _ in 0..400 {
        if !path.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("path was not removed before timeout: {}", path.display());
}

#[cfg(unix)]
fn wait_for_file(path: &std::path::Path) {
    for _ in 0..400 {
        if path.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("file did not appear before timeout: {}", path.display());
}

#[cfg(unix)]
fn wait_for_log_entry(path: &std::path::Path, needle: &str) -> String {
    for _ in 0..400 {
        let contents = std::fs::read_to_string(path).unwrap_or_default();
        if contents.contains(needle) {
            return contents;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("log entry {needle:?} did not appear in {}", path.display());
}

#[cfg(unix)]
fn send_shutdown_server(path: &std::path::Path) {
    let mut stream = connect_unix_stream(path);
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
    let mut stream = connect_unix_stream(path);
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
fn send_json_request_timeout(
    path: &std::path::Path,
    request: &serde_json::Value,
    timeout: Duration,
) -> serde_json::Value {
    let mut stream = connect_unix_stream(path);
    stream.set_read_timeout(Some(timeout)).unwrap();
    let mut payload = serde_json::to_vec(request).expect("request should serialize");
    payload.push(b'\n');
    stream
        .write_all(&payload)
        .expect("request write should succeed");

    let deadline = std::time::Instant::now() + timeout;
    let mut response = Vec::new();
    loop {
        let mut chunk = [0_u8; 4096];
        match stream.read(&mut chunk) {
            Ok(0) => panic!("daemon closed connection before responding"),
            Ok(n) => {
                response.extend_from_slice(&chunk[..n]);
                if response.contains(&b'\n') {
                    let end = response
                        .iter()
                        .position(|byte| *byte == b'\n')
                        .expect("response newline was found");
                    return serde_json::from_slice(&response[..end])
                        .expect("response should be valid json");
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) && std::time::Instant::now() < deadline =>
            {
                continue;
            }
            Err(error) => panic!("daemon response was not received within {timeout:?}: {error}"),
        }
    }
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

#[cfg(unix)]
fn read_json_stream_response_timeout(
    stream: &mut UnixStream,
    timeout: Duration,
) -> serde_json::Value {
    let deadline = std::time::Instant::now() + timeout;
    let mut response = Vec::new();
    loop {
        let mut byte = [0_u8; 1];
        match stream.read(&mut byte) {
            Ok(1) => {
                response.push(byte[0]);
                if byte[0] == b'\n' {
                    return serde_json::from_slice(&response)
                        .expect("response should be valid JSON");
                }
            }
            Ok(_) => panic!("daemon closed connection mid-response"),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) && std::time::Instant::now() < deadline =>
            {
                continue;
            }
            Err(error) => panic!("JSON response was not received within {timeout:?}: {error}"),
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
    read_bser_frame_with_timeout(stream, Duration::from_secs(15))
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
fn assert_independent_sockname_response(frame: &[u8], socket: &std::path::Path) {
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
