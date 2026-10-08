/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(unix)]

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::thread;

use watchman::pdu::GetSockNameResponse;
use watchman::protocol::{Encoding, ProtocolState};
use watchman::{CanonicalPath, Connector};

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn rust_daemon_phase8_connector_discovery_and_request_parity() {
    let _lock = env_lock().lock().unwrap();
    let _sock_guard = EnvVarGuard::unset("WATCHMAN_SOCK");

    let root = temp_path("phase8-root");
    fs::create_dir_all(root.join("nested")).unwrap();
    fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    // Root resolution canonicalizes, so the fixture must compare canonical
    // paths on platforms where the temp dir is a symlink.
    let root = fs::canonicalize(&root).unwrap();

    let sock = temp_path("phase8-sock");
    let _ = fs::remove_file(&sock);
    let server = spawn_server(&sock, ProtocolState::default(), 3);
    wait_for_socket(&sock);

    let cli = temp_path("phase8-watchman-cli");
    write_discovery_cli(&cli, &sock);

    let client = Connector::new()
        .watchman_cli_path(&cli)
        .connect()
        .await
        .unwrap();
    let version = client.version().await.unwrap();
    assert!(!version.version.is_empty());

    let sockname: GetSockNameResponse = client.generic_request(&["get-sockname"]).await.unwrap();
    assert_eq!(sockname.sockname, Some(sock.clone()));
    assert_eq!(sockname.unix_domain, None);

    let resolved = client
        .resolve_root(CanonicalPath::canonicalize(root.join("nested")).unwrap())
        .await
        .unwrap();
    assert_eq!(resolved.project_root(), root.as_path());
    assert_eq!(resolved.project_relative_path(), Some(Path::new("nested")));

    drop(client);
    server.join().unwrap();
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn rust_daemon_phase8_watchman_sock_precedence_over_cli_discovery() {
    let _lock = env_lock().lock().unwrap();

    let root = temp_path("phase8-watchman-sock-root");
    fs::create_dir_all(root.join("nested")).unwrap();
    fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    // Root resolution canonicalizes, so the fixture must compare canonical
    // paths on platforms where the temp dir is a symlink.
    let root = fs::canonicalize(&root).unwrap();

    let sock = temp_path("phase8-watchman-sock");
    let _ = fs::remove_file(&sock);
    let server = spawn_server(&sock, ProtocolState::default(), 2);
    wait_for_socket(&sock);

    let cli = temp_path("phase8-watchman-sock-cli");
    write_bad_discovery_cli(&cli);

    let _sock_guard = EnvVarGuard::set("WATCHMAN_SOCK", sock.as_os_str());

    let client = Connector::new()
        .watchman_cli_path(&cli)
        .connect()
        .await
        .unwrap();
    let sockname: GetSockNameResponse = client.generic_request(&["get-sockname"]).await.unwrap();
    assert_eq!(sockname.sockname, Some(sock.clone()));
    assert_eq!(sockname.unix_domain, None);

    let resolved = client
        .resolve_root(CanonicalPath::canonicalize(root.join("nested")).unwrap())
        .await
        .unwrap();
    assert_eq!(resolved.project_root(), root.as_path());

    drop(client);
    server.join().unwrap();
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

fn write_discovery_cli(cli: &Path, sock: &Path) {
    let payload = serde_bser::ser::serialize(
        Vec::new(),
        serde_json::json!({"version":"<version>","sockname": "/tmp/legacy.sock", "unix_domain": sock}),
    )
    .unwrap();
    fs::write(
        cli,
        format!(
            "#!/bin/sh\npython3 - <<'PY'\nimport sys\nsys.stdout.buffer.write(bytes.fromhex('{}'))\nPY\n",
            bytes_to_hex(&payload)
        ),
    )
    .unwrap();
    let mut perms = fs::metadata(cli).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(cli, perms).unwrap();
}

fn write_bad_discovery_cli(cli: &Path) {
    fs::write(
        cli,
        "#!/bin/sh\necho 'cli discovery should not execute when WATCHMAN_SOCK is set' >&2\nexit 42\n",
    )
    .unwrap();
    let mut perms = fs::metadata(cli).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(cli, perms).unwrap();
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
            let envelopes = state.handle_request(&request, sock.to_str().unwrap());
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
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("socket was not created: {}", sock.display());
}

fn temp_path(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "watchman-client-phase8-{}-{}",
        std::process::id(),
        name
    ));
    let _ = fs::remove_dir_all(&path);
    let _ = fs::remove_file(&path);
    path
}

fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{:02x}", b);
    }
    out
}
