/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#[cfg(unix)]
use serde_json::json;
#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
#[cfg(unix)]
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
#[cfg(unix)]
use std::time::Duration;

mod common;

use watchman::args::Args;
use watchman::daemon::{run_foreground, spawn_background};
use watchman::process_lock::{ProcessLock, read_pidfile};
use watchman::signals;

fn unique_path(name: &str) -> PathBuf {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("watchman-{name}-{}-{id}", std::process::id()))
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
        unix_listener_path: socket,
        named_pipe_path: None,
        logfile: None,
        statefile: None,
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
fn foreground_startup_does_not_autowire_cpp_delegate() {
    let _guard = lifecycle_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    let socket = unique_path("delegate-disabled.sock");
    let pidfile = unique_path("delegate-disabled.pid");
    let delegate_socket = socket.with_file_name(format!(
        "{}.cpp",
        socket.file_name().unwrap().to_string_lossy()
    ));
    let args = Args {
        foreground: true,
        unix_listener_path: socket,
        named_pipe_path: None,
        logfile: None,
        statefile: None,
        pidfile: Some(pidfile.clone()),
    };

    std::env::set_var("WATCHMAN_RUST_EXIT_AFTER_BIND", "1");
    run_foreground(args).expect("foreground run should initialize without delegate sidecar");
    std::env::remove_var("WATCHMAN_RUST_EXIT_AFTER_BIND");

    assert!(
        !delegate_socket.exists(),
        "daemon startup should not create a delegated C++ socket"
    );

    let _ = std::fs::remove_file(&pidfile);
}

#[test]
fn background_spawn_refuses_second_instance() {
    let socket = unique_path("background.sock");
    let pidfile = unique_path("background.pid");
    let _first = ProcessLock::try_acquire(&pidfile).expect("first lock should succeed");
    let args = Args {
        foreground: false,
        unix_listener_path: socket,
        named_pipe_path: None,
        logfile: None,
        statefile: None,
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
        unix_listener_path: socket.clone(),
        named_pipe_path: None,
        logfile: None,
        statefile: None,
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
        unix_listener_path: socket.clone(),
        named_pipe_path: None,
        logfile: None,
        statefile: None,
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
        unix_listener_path: socket.clone(),
        named_pipe_path: None,
        logfile: None,
        statefile: None,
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
        unix_listener_path: socket.clone(),
        named_pipe_path: None,
        logfile: None,
        statefile: None,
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
        unix_listener_path: socket.clone(),
        named_pipe_path: None,
        logfile: None,
        statefile: None,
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
