/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#[cfg(unix)]
use nix::unistd::getgroups;
#[cfg(unix)]
use nix::unistd::{Gid, Group, Uid};
#[cfg(unix)]
use serde_json::json;
#[cfg(unix)]
use std::collections::HashSet;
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
#[cfg(unix)]
use watchman::pdu::GetSockNameResponse;

pub mod common;

use watchman::args::Args;
use watchman::daemon::{run_foreground, spawn_background};
use watchman::process_lock::{ProcessLock, read_pidfile};
use watchman::signals;
#[cfg(unix)]
use watchman::socket_perms::ensure_runtime_directory;

fn unique_path(name: &str) -> PathBuf {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    static RUNTIME_DIR: OnceLock<PathBuf> = OnceLock::new();
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let base = RUNTIME_DIR.get_or_init(|| {
        let base = std::env::temp_dir().join(format!("watchman-tests-{}", std::process::id()));
        #[cfg(unix)]
        ensure_runtime_directory(&base, Uid::current()).unwrap();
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
fn foreground_startup_applies_socket_mode_and_gid_from_config() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let runtime_dir = secure_runtime_dir("sock-perms-runtime");

    let socket = runtime_dir.join("watchman.sock");
    let pidfile = unique_path("sock-perms.pid");
    let config = unique_path("sock-perms.json");
    let group = current_group();
    std::fs::write(
        &config,
        format!(
            "{{\n  \"sock_group\": \"{}\",\n  \"sock_access\": {{ \"group\": true }}\n}}\n",
            group.name,
        ),
    )
    .unwrap();
    let _config_guard = EnvVarGuard::set("WATCHMAN_CONFIG_FILE", &config);
    let _bind_exit_guard = EnvVarGuard::set("WATCHMAN_RUST_EXIT_AFTER_BIND", "1");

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

    run_foreground(args).expect("startup should apply socket permissions");

    let metadata = std::fs::metadata(&socket).expect("socket should exist after bind exit hook");
    assert_eq!(metadata.mode() & 0o777, 0o660);
    assert_eq!(metadata.gid(), group.gid.as_raw());

    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_file(&pidfile);
    let _ = std::fs::remove_file(&config);
    cleanup_runtime_dir(&runtime_dir);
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
    ensure_runtime_directory(&runtime_dir, Uid::current()).unwrap();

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
    let group = current_group();
    assert_eq!(directory.mode() & 0o7777, 0o2700);
    assert_eq!(directory.gid(), group.gid.as_raw());
    assert_eq!(socket_metadata.mode() & 0o777, 0o600);
    assert_eq!(socket_metadata.gid(), group.gid.as_raw());

    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_file(&pidfile);
    cleanup_runtime_dir(&runtime_dir);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn foreground_startup_rejects_invalid_sock_group() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let runtime_dir = secure_runtime_dir("invalid-sock-group-runtime");
    let socket = runtime_dir.join("watchman.sock");
    let pidfile = unique_path("invalid-sock-group.pid");
    let config = unique_path("invalid-sock-group.json");
    let group_name = format!(
        "watchman-missing-group-{}",
        unique_path("invalid-group-name")
            .file_name()
            .unwrap()
            .to_string_lossy()
    );
    std::fs::write(
        &config,
        format!("{{\n  \"sock_group\": \"{group_name}\"\n}}\n"),
    )
    .unwrap();
    let _config_guard = EnvVarGuard::set("WATCHMAN_CONFIG_FILE", &config);

    let err = run_foreground(socket_args(socket, pidfile.clone()))
        .expect_err("startup should reject an unknown sock_group");
    let message = format!("{err:#}");
    assert!(
        message.contains("resolving sock_group for socket directory"),
        "unexpected error: {message}"
    );
    assert!(
        message.contains(&format!("group '{group_name}' does not exist")),
        "unexpected error: {message}"
    );

    let _ = std::fs::remove_file(&pidfile);
    let _ = std::fs::remove_file(&config);
    cleanup_runtime_dir(&runtime_dir);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn foreground_startup_rejects_sock_group_when_user_is_not_a_member() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let Some(group) = non_member_group(current_group().gid.as_raw()) else {
        eprintln!("skipping non-member sock_group lifecycle test: no suitable group found");
        return;
    };

    let runtime_dir = secure_runtime_dir("non-member-sock-group-runtime");
    let socket = runtime_dir.join("watchman.sock");
    let pidfile = unique_path("non-member-sock-group.pid");
    let config = unique_path("non-member-sock-group.json");
    std::fs::write(
        &config,
        format!("{{\n  \"sock_group\": \"{}\"\n}}\n", group.name),
    )
    .unwrap();
    let _config_guard = EnvVarGuard::set("WATCHMAN_CONFIG_FILE", &config);

    let err = run_foreground(socket_args(socket, pidfile.clone()))
        .expect_err("startup should reject sock_group values for non-member groups");
    let message = format!("{err:#}");
    assert!(
        message.contains(&format!("setting group {} on socket directory", group.name)),
        "unexpected error: {message}"
    );
    assert!(
        message.contains("Operation not permitted") || message.contains("permission denied"),
        "unexpected error: {message}"
    );

    let _ = std::fs::remove_file(&pidfile);
    let _ = std::fs::remove_file(&config);
    cleanup_runtime_dir(&runtime_dir);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn foreground_startup_applies_explicit_current_sock_group() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let runtime_dir = secure_runtime_dir("explicit-current-group-runtime");
    let socket = runtime_dir.join("watchman.sock");
    let pidfile = unique_path("explicit-current-group.pid");
    let config = unique_path("explicit-current-group.json");
    let group = current_group();
    std::fs::write(
        &config,
        format!("{{\n  \"sock_group\": \"{}\"\n}}\n", group.name),
    )
    .unwrap();
    let _config_guard = EnvVarGuard::set("WATCHMAN_CONFIG_FILE", &config);
    let _bind_exit_guard = EnvVarGuard::set("WATCHMAN_RUST_EXIT_AFTER_BIND", "1");

    run_foreground(socket_args(socket.clone(), pidfile.clone()))
        .expect("startup should apply an explicit current sock_group");

    let directory = std::fs::metadata(&runtime_dir).expect("socket directory should exist");
    let socket_metadata =
        std::fs::metadata(&socket).expect("socket should exist after bind exit hook");
    assert_eq!(directory.gid(), group.gid.as_raw());
    assert_eq!(socket_metadata.gid(), group.gid.as_raw());

    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_file(&pidfile);
    let _ = std::fs::remove_file(&config);
    cleanup_runtime_dir(&runtime_dir);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn foreground_startup_applies_sock_access_group_permissions() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let runtime_dir = secure_runtime_dir("sock-access-group-runtime");
    let socket = runtime_dir.join("watchman.sock");
    let pidfile = unique_path("sock-access-group.pid");
    let config = unique_path("sock-access-group.json");
    std::fs::write(&config, "{\n  \"sock_access\": { \"group\": true }\n}\n").unwrap();
    let _config_guard = EnvVarGuard::set("WATCHMAN_CONFIG_FILE", &config);
    let _bind_exit_guard = EnvVarGuard::set("WATCHMAN_RUST_EXIT_AFTER_BIND", "1");

    run_foreground(socket_args(socket.clone(), pidfile.clone()))
        .expect("startup should widen socket permissions for group access");

    let directory = std::fs::metadata(&runtime_dir).expect("socket directory should exist");
    let socket_metadata =
        std::fs::metadata(&socket).expect("socket should exist after bind exit hook");
    assert_eq!(directory.mode() & 0o7777, 0o2750);
    assert_eq!(socket_metadata.mode() & 0o777, 0o660);

    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_file(&pidfile);
    let _ = std::fs::remove_file(&config);
    cleanup_runtime_dir(&runtime_dir);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn foreground_startup_applies_sock_access_group_and_other_permissions() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let runtime_dir = secure_runtime_dir("sock-access-others-runtime");
    let socket = runtime_dir.join("watchman.sock");
    let pidfile = unique_path("sock-access-others.pid");
    let config = unique_path("sock-access-others.json");
    std::fs::write(
        &config,
        "{\n  \"sock_access\": { \"group\": true, \"others\": true }\n}\n",
    )
    .unwrap();
    let _config_guard = EnvVarGuard::set("WATCHMAN_CONFIG_FILE", &config);
    let _bind_exit_guard = EnvVarGuard::set("WATCHMAN_RUST_EXIT_AFTER_BIND", "1");

    run_foreground(socket_args(socket.clone(), pidfile.clone()))
        .expect("startup should widen socket permissions for group and others");

    let directory = std::fs::metadata(&runtime_dir).expect("socket directory should exist");
    let socket_metadata =
        std::fs::metadata(&socket).expect("socket should exist after bind exit hook");
    assert_eq!(directory.mode() & 0o7777, 0o2755);
    assert_eq!(socket_metadata.mode() & 0o777, 0o666);

    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_file(&pidfile);
    let _ = std::fs::remove_file(&config);
    cleanup_runtime_dir(&runtime_dir);
    signals::reset_stop_state_for_test();
}

#[cfg(unix)]
#[test]
fn foreground_startup_updates_existing_socket_directory_group() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    let current = current_group();
    let Some(group) = supplementary_member_group(current.gid.as_raw()) else {
        eprintln!("skipping sock_group change lifecycle test: no supplementary group found");
        return;
    };

    let runtime_dir = secure_runtime_dir("sock-group-change-runtime");
    let socket = runtime_dir.join("watchman.sock");
    let pidfile = unique_path("sock-group-change.pid");
    let config = unique_path("sock-group-change.json");
    std::fs::write(
        &config,
        format!("{{\n  \"sock_group\": \"{}\"\n}}\n", group.name),
    )
    .unwrap();
    let _config_guard = EnvVarGuard::set("WATCHMAN_CONFIG_FILE", &config);
    let _bind_exit_guard = EnvVarGuard::set("WATCHMAN_RUST_EXIT_AFTER_BIND", "1");

    run_foreground(socket_args(socket.clone(), pidfile.clone()))
        .expect("startup should update an existing directory to the configured sock_group");

    let directory = std::fs::metadata(&runtime_dir).expect("socket directory should exist");
    let socket_metadata =
        std::fs::metadata(&socket).expect("socket should exist after bind exit hook");
    assert_eq!(directory.gid(), group.gid.as_raw());
    assert_eq!(socket_metadata.gid(), group.gid.as_raw());
    assert_ne!(group.gid.as_raw(), current.gid.as_raw());

    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_file(&pidfile);
    let _ = std::fs::remove_file(&config);
    cleanup_runtime_dir(&runtime_dir);
    signals::reset_stop_state_for_test();
}

#[cfg(target_os = "linux")]
#[test]
fn foreground_startup_applies_secondary_sock_group_acl_when_supported() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock_guard();
    signals::reset_stop_state_for_test();

    if let Err(reason) = require_getfacl() {
        eprintln!("skipping ACL lifecycle test: {reason}");
        return;
    }

    let runtime_dir = secure_runtime_dir("sock-acl-runtime");

    let socket = runtime_dir.join("watchman.sock");
    let pidfile = unique_path("sock-acl.pid");
    let config = unique_path("sock-acl.json");
    let group = alternate_group(current_group().gid.as_raw());
    std::fs::write(
        &config,
        format!("{{\n  \"secondary_sock_group\": \"{}\"\n}}\n", group.name),
    )
    .unwrap();
    let _config_guard = EnvVarGuard::set("WATCHMAN_CONFIG_FILE", &config);
    let _bind_exit_guard = EnvVarGuard::set("WATCHMAN_RUST_EXIT_AFTER_BIND", "1");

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

    match run_foreground(args) {
        Ok(()) => {}
        Err(err) if acl_is_unsupported(&err) => {
            eprintln!("skipping ACL lifecycle test: {err:#}");
            let _ = std::fs::remove_file(&socket);
            let _ = std::fs::remove_file(&pidfile);
            let _ = std::fs::remove_file(&config);
            cleanup_runtime_dir(&runtime_dir);
            signals::reset_stop_state_for_test();
            return;
        }
        Err(err) => panic!("startup should apply ACLs: {err:#}"),
    }

    assert_acl_effective_permissions(&runtime_dir, &group.name, "r-x", "r-x");
    assert_acl_effective_permissions(&socket, &group.name, "rw-", "rw-");

    let _ = std::fs::remove_file(&socket);
    let _ = std::fs::remove_file(&pidfile);
    let _ = std::fs::remove_file(&config);
    cleanup_runtime_dir(&runtime_dir);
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

    let response: GetSockNameResponse =
        serde_bser::from_slice(&output.stdout).expect("cli output should be bser");
    assert_eq!(response.sockname, Some(socket.clone()));
    assert_eq!(response.unix_domain, Some(socket.clone()));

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

    let response: GetSockNameResponse =
        serde_bser::from_slice(&output.stdout).expect("cli output should be bser");
    assert_eq!(response.sockname, Some(socket.clone()));
    assert_eq!(response.unix_domain, Some(socket.clone()));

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

    let response: serde_json::Value =
        serde_bser::from_slice(&output.stdout).expect("cli output should be bser");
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

    let response: serde_json::Value =
        serde_bser::from_slice(&output.stdout).expect("cli output should be bser");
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

    let response: GetSockNameResponse =
        serde_bser::from_slice(&output.stdout).expect("cli output should be bser");
    assert_eq!(response.sockname, Some(socket.clone()));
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

    let response: GetSockNameResponse =
        serde_bser::from_slice(&output.stdout).expect("cli output should be bser");
    assert_eq!(response.sockname, Some(socket.clone()));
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

    let response: GetSockNameResponse =
        serde_bser::from_slice(&output.stdout).expect("cli output should be bser");
    assert_eq!(response.sockname, Some(socket.clone()));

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

    let subscribe_output = Command::new(env!("CARGO_BIN_EXE_watchman"))
        .args([
            "--sockname",
            socket.to_str().unwrap(),
            "subscribe",
            root.to_str().unwrap(),
            "cli-sub",
            "{\"fields\":[\"name\"]}",
        ])
        .output()
        .expect("subscribe cli request should run");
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
fn current_group() -> Group {
    Group::from_gid(Gid::from_raw(unsafe { libc::getegid() }))
        .expect("primary group lookup should succeed")
        .expect("primary group should exist")
}

#[cfg(unix)]
fn secure_runtime_dir(name: &str) -> PathBuf {
    let path = unique_path(name);
    ensure_runtime_directory(&path, Uid::current()).unwrap();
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

#[cfg(target_os = "linux")]
fn require_getfacl() -> Result<(), &'static str> {
    match Command::new("getfacl")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    {
        Ok(status) if status.success() => Ok(()),
        Ok(_) => Err("getfacl is installed but not runnable"),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Err("getfacl is not installed"),
        Err(_) => Err("getfacl could not be executed"),
    }
}

#[cfg(target_os = "linux")]
fn acl_is_unsupported(err: &anyhow::Error) -> bool {
    let message = format!("{err:#}").to_ascii_lowercase();
    message.contains("operation not supported")
        || message.contains("not supported")
        || message.contains("no data available")
}

#[cfg(target_os = "linux")]
fn assert_acl_effective_permissions(
    path: &std::path::Path,
    group_name: &str,
    permissions: &str,
    effective_permissions: &str,
) {
    let output = Command::new("getfacl")
        .args(["-c", "-e"])
        .arg(path)
        .output()
        .expect("getfacl should execute for ACL assertions");
    assert!(
        output.status.success(),
        "getfacl should succeed for {}: {}",
        path.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("getfacl output should be utf-8");
    let expected_entry_prefix = format!("group:{group_name}:{permissions}");
    let expected_effective = format!("#effective:{effective_permissions}");
    let matching_entry = stdout
        .lines()
        .find(|line| line.starts_with(&expected_entry_prefix))
        .unwrap_or_else(|| {
            panic!(
                "expected ACL entry {expected_entry_prefix} for {} but got:\n{stdout}",
                path.display()
            )
        });

    assert!(
        matching_entry.contains(&expected_effective),
        "expected ACL effective permissions {expected_effective} for {} but got entry:\n{matching_entry}\nfull getfacl output:\n{stdout}",
        path.display(),
    );
}

#[cfg(unix)]
fn alternate_group(current_gid: u32) -> Group {
    for name in ["root", "daemon", "nogroup", "nobody", "wheel", "staff"] {
        if let Ok(Some(group)) = Group::from_name(name) {
            if group.gid.as_raw() != current_gid {
                return group;
            }
        }
    }

    panic!("expected at least one system group with gid different from {current_gid}");
}

#[cfg(unix)]
fn supplementary_member_group(current_gid: u32) -> Option<Group> {
    getgroups().ok()?.into_iter().find_map(|gid| {
        (gid.as_raw() != current_gid)
            .then(|| Group::from_gid(gid).ok().flatten())
            .flatten()
    })
}

#[cfg(unix)]
fn non_member_group(current_gid: u32) -> Option<Group> {
    let mut member_gids = HashSet::from([current_gid]);
    if let Ok(groups) = getgroups() {
        member_gids.extend(groups.into_iter().map(|gid| gid.as_raw()));
    }

    for name in [
        "root", "daemon", "nogroup", "nobody", "bin", "sys", "wheel", "staff", "adm", "www-data",
        "users",
    ] {
        if let Ok(Some(group)) = Group::from_name(name) {
            if !member_gids.contains(&group.gid.as_raw()) {
                return Some(group);
            }
        }
    }

    None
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
        .write_all(&encode_bser_v1(&[json!("get-pid")]))
        .expect("get-pid write should succeed");
    let pid_response = read_bser_frame(&mut stream);
    assert_eq!(&pid_response[..3], &[0, 1, 0x05]);
    assert!(
        decode_bser_v1_response(&pid_response)["pid"]
            .as_u64()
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
        decode_bser_v1_response(&version_response)["capabilities"]["bser-v2"],
        json!(true)
    );

    stream
        .write_all(&encode_bser_v1(&[json!("shutdown-server")]))
        .expect("shutdown write should succeed");
    let shutdown_response = read_bser_frame(&mut stream);
    assert_eq!(
        decode_bser_v1_response(&shutdown_response)["shutdown-server"],
        json!(true)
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
fn oversized_daemon_peer_is_rejected_without_affecting_valid_peer() {
    const MAX_REQUEST_FRAME_BYTES: usize = 16 * 1024 * 1024;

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
    frame.extend_from_slice(&(MAX_REQUEST_FRAME_BYTES as i32).to_le_bytes());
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
fn encode_bser_v1(value: &impl serde::Serialize) -> Vec<u8> {
    let v2 = serde_bser::ser::serialize(Vec::new(), value).unwrap();
    let (payload_len, payload_offset) = parse_bser_int(&v2, 6).unwrap();
    assert!(payload_len >= 0, "payload length should be non-negative");
    let payload_end = payload_offset
        .checked_add(payload_len as usize)
        .expect("payload length should not overflow");
    let payload = &v2[payload_offset..payload_end];

    let mut v1 = Vec::with_capacity(payload.len() + 7);
    v1.extend_from_slice(&[0, 1, 0x05]);
    v1.extend_from_slice(&(payload.len() as i32).to_le_bytes());
    v1.extend_from_slice(payload);
    v1
}

#[cfg(unix)]
fn read_bser_frame(stream: &mut UnixStream) -> Vec<u8> {
    let mut frame = Vec::new();
    loop {
        let mut byte = [0; 1];
        let read = stream.read(&mut byte).expect("frame read should succeed");
        assert!(read > 0, "daemon closed connection mid-frame");
        frame.push(byte[0]);
        if let Some(expected_len) = bser_frame_len(&frame) {
            while frame.len() < expected_len {
                let mut chunk = vec![0; expected_len - frame.len()];
                let read = stream.read(&mut chunk).expect("frame read should succeed");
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
    if buffer.len() < 2 {
        return None;
    }
    let len_offset = match &buffer[..2] {
        [0, 1] => 2,
        [0, 2] => 6,
        _ => panic!("unexpected BSER header: {buffer:?}"),
    };
    let (payload_len, payload_offset) = parse_bser_int(buffer, len_offset)?;
    if payload_len < 0 {
        return None;
    }
    payload_offset.checked_add(payload_len as usize)
}

#[cfg(unix)]
fn parse_bser_int(buffer: &[u8], offset: usize) -> Option<(i64, usize)> {
    let opcode = *buffer.get(offset)?;
    match opcode {
        0x03 => Some((
            i8::from_le_bytes([*buffer.get(offset + 1)?]) as i64,
            offset + 2,
        )),
        0x04 => {
            let end = offset + 3;
            let bytes: [u8; 2] = buffer.get(offset + 1..end)?.try_into().ok()?;
            Some((i16::from_le_bytes(bytes) as i64, end))
        }
        0x05 => {
            let end = offset + 5;
            let bytes: [u8; 4] = buffer.get(offset + 1..end)?.try_into().ok()?;
            Some((i32::from_le_bytes(bytes) as i64, end))
        }
        0x06 => {
            let end = offset + 9;
            let bytes: [u8; 8] = buffer.get(offset + 1..end)?.try_into().ok()?;
            Some((i64::from_le_bytes(bytes), end))
        }
        _ => panic!("unexpected BSER int opcode: {opcode:#x}"),
    }
}

#[cfg(unix)]
fn decode_bser_v1_response(frame: &[u8]) -> serde_json::Value {
    let mut normalized = Vec::with_capacity(frame.len() + 4);
    normalized.extend_from_slice(&[0, 2, 0, 0, 0, 0]);
    normalized.extend_from_slice(&frame[2..]);
    serde_bser::from_slice(&normalized).unwrap()
}
