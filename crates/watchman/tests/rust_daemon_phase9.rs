/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(unix)]

use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use watchman::config::reload_global_config;
use watchman::protocol::{Encoding, ProtocolState};
use watchman::signals;
use watchman::{CanonicalPath, Connector};

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn rust_daemon_phase9_watchman_config_file_controls_root_resolution() {
    let _lock = env_lock().lock().unwrap();
    let _config_guard = EnvVarGuard::set("WATCHMAN_CONFIG_FILE", temp_path("phase9-config.json"));
    let _home_guard = EnvVarGuard::unset("HOME");

    let config_path = std::env::var_os("WATCHMAN_CONFIG_FILE").unwrap();
    fs::write(&config_path, b"{\"root_files\":[\".phase9-root\"]}\n").unwrap();
    reload_global_config().unwrap();

    let root = temp_path("phase9-root-resolution-root");
    fs::create_dir_all(root.join("nested")).unwrap();
    fs::write(root.join(".phase9-root"), b"marker\n").unwrap();
    // Root resolution canonicalizes, so fixtures compare canonical paths on
    // platforms where the temp dir is a symlink.
    let root = fs::canonicalize(&root).unwrap();

    let sock = temp_path("phase9-root-resolution-sock");
    let _ = fs::remove_file(&sock);
    let server = spawn_server(&sock, ProtocolState::default(), 1);
    wait_for_socket(&sock);

    let client = Connector::new()
        .unix_domain_socket(&sock)
        .connect()
        .await
        .unwrap();
    let resolved = client
        .resolve_root(CanonicalPath::canonicalize(root.join("nested")).unwrap())
        .await
        .unwrap();

    assert_eq!(resolved.project_root(), root.as_path());
    assert_eq!(resolved.project_relative_path(), Some(Path::new("nested")));

    drop(client);
    server.join().unwrap();
    let _ = reload_global_config();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn rust_daemon_phase9_sighup_reload_reaps_idle_root_without_restart() {
    let _lock = env_lock().lock().unwrap();
    signals::reset_reload_state_for_test();
    let _config_guard = EnvVarGuard::set(
        "WATCHMAN_CONFIG_FILE",
        temp_path("phase9-reload-config.json"),
    );
    let _home_guard = EnvVarGuard::unset("HOME");

    let config_path = std::env::var_os("WATCHMAN_CONFIG_FILE").unwrap();
    fs::write(&config_path, b"{\"idle_reap_age_seconds\":60}\n").unwrap();
    reload_global_config().unwrap();

    let root = temp_path("phase9-reload-root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

    let sock = temp_path("phase9-reload-sock");
    let _ = fs::remove_file(&sock);
    let state = Arc::new(Mutex::new(ProtocolState::default()));
    let server = spawn_shared_server(&sock, Arc::clone(&state), 2);
    wait_for_socket(&sock);

    let client = Connector::new()
        .unix_domain_socket(&sock)
        .connect()
        .await
        .unwrap();
    let _resolved = client
        .resolve_root(CanonicalPath::canonicalize(&root).unwrap())
        .await
        .unwrap();

    fs::write(&config_path, b"{\"idle_reap_age_seconds\":1}\n").unwrap();
    signals::request_reload();
    let errors = state.lock().unwrap().poll_runtime_activity();
    assert!(errors.is_empty(), "poll errors during reload: {errors:?}");

    thread::sleep(Duration::from_secs(2));
    let errors = state.lock().unwrap().poll_runtime_activity();
    assert!(errors.is_empty(), "poll errors after reload: {errors:?}");

    let watch_list = client.watch_list().await.unwrap();
    assert!(!watch_list.roots.contains(&root));

    drop(client);
    server.join().unwrap();
    let _ = reload_global_config();
    signals::reset_reload_state_for_test();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn rust_daemon_phase9_local_root_config_overrides_reloaded_global_idle_reap() {
    let _lock = env_lock().lock().unwrap();
    signals::reset_reload_state_for_test();
    let _config_guard = EnvVarGuard::set(
        "WATCHMAN_CONFIG_FILE",
        temp_path("phase9-local-override-config.json"),
    );
    let _home_guard = EnvVarGuard::unset("HOME");

    let config_path = std::env::var_os("WATCHMAN_CONFIG_FILE").unwrap();
    fs::write(&config_path, b"{\"idle_reap_age_seconds\":60}\n").unwrap();
    reload_global_config().unwrap();

    let root = temp_path("phase9-local-override-root");
    fs::create_dir_all(&root).unwrap();
    // Root resolution canonicalizes, so fixtures compare canonical paths on
    // platforms where the temp dir is a symlink.
    let root = fs::canonicalize(&root).unwrap();
    fs::write(
        root.join(".watchmanconfig"),
        b"{\"idle_reap_age_seconds\":60}\n",
    )
    .unwrap();

    let sock = temp_path("phase9-local-override-sock");
    let _ = fs::remove_file(&sock);
    let state = Arc::new(Mutex::new(ProtocolState::default()));
    let server = spawn_shared_server(&sock, Arc::clone(&state), 2);
    wait_for_socket(&sock);

    let client = Connector::new()
        .unix_domain_socket(&sock)
        .connect()
        .await
        .unwrap();
    let _resolved = client
        .resolve_root(CanonicalPath::canonicalize(&root).unwrap())
        .await
        .unwrap();

    fs::write(&config_path, b"{\"idle_reap_age_seconds\":1}\n").unwrap();
    signals::request_reload();
    let errors = state.lock().unwrap().poll_runtime_activity();
    assert!(errors.is_empty(), "poll errors during reload: {errors:?}");

    thread::sleep(Duration::from_secs(2));
    let errors = state.lock().unwrap().poll_runtime_activity();
    assert!(errors.is_empty(), "poll errors after reload: {errors:?}");

    let watch_list = client.watch_list().await.unwrap();
    assert!(watch_list.roots.contains(&root));

    drop(client);
    server.join().unwrap();
    let _ = reload_global_config();
    signals::reset_reload_state_for_test();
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

    fn unset(key: &'static str) -> Self {
        let old = std::env::var_os(key);
        std::env::remove_var(key);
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

fn env_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn spawn_server(
    sock: &Path,
    mut state: ProtocolState,
    expected_requests: usize,
) -> thread::JoinHandle<()> {
    let sock = sock.to_path_buf();
    thread::spawn(move || {
        let listener = UnixListener::bind(&sock).unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        for _ in 0..expected_requests {
            let mut buf = vec![0; 64 * 1024];
            let n = stream.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            buf.truncate(n);
            let request: Vec<serde_json::Value> = serde_bser::from_slice(&buf).unwrap();
            let envelopes = state.handle_request(&request, "/tmp/rust-phase9.sock");
            for envelope in envelopes {
                write_envelope(&mut stream, Encoding::BserV2, &envelope);
            }
        }
    })
}

fn spawn_shared_server(
    sock: &Path,
    state: Arc<Mutex<ProtocolState>>,
    expected_requests: usize,
) -> thread::JoinHandle<()> {
    let sock = sock.to_path_buf();
    thread::spawn(move || {
        let listener = UnixListener::bind(&sock).unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        for _ in 0..expected_requests {
            let mut buf = vec![0; 64 * 1024];
            let n = stream.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            buf.truncate(n);
            let request: Vec<serde_json::Value> = serde_bser::from_slice(&buf).unwrap();
            let envelopes = state
                .lock()
                .unwrap()
                .handle_request(&request, "/tmp/rust-phase9.sock");
            for envelope in envelopes {
                write_envelope(&mut stream, Encoding::BserV2, &envelope);
            }
        }
    })
}

fn write_envelope(stream: &mut StdUnixStream, encoding: Encoding, envelope: &serde_json::Value) {
    match encoding {
        Encoding::Json => {
            let mut text = serde_json::to_vec(envelope).unwrap();
            text.push(b'\n');
            stream.write_all(&text).unwrap();
        }
        Encoding::BserV1 | Encoding::BserV2 => {
            let bytes = serde_bser::ser::serialize(Vec::new(), envelope).unwrap();
            stream.write_all(&bytes).unwrap();
        }
    }
}

fn wait_for_socket(sock: &Path) {
    for _ in 0..50 {
        if sock.exists() {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("socket was not created: {}", sock.display());
}

fn temp_path(name: &str) -> PathBuf {
    // A compact prefix keeps socket fixtures under Darwin's SUN_LEN even when
    // the host TMPDIR is long.
    let path = std::env::temp_dir().join(format!("wcp9-{}-{}", std::process::id(), name));
    let _ = fs::remove_dir_all(&path);
    let _ = fs::remove_file(&path);
    path
}
