/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use watchman::Connector;
use watchman::Error;

struct EnvVarGuard {
    key: &'static str,
    old: Option<std::ffi::OsString>,
}

impl EnvVarGuard {
    fn set(key: &'static str, value: &std::path::Path) -> Self {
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

fn env_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(())).lock().unwrap()
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn watchman_sock_takes_precedence() {
    let _guard = env_test_lock();
    let sock = temp_path("WATCHMAN_SOCK");
    let _guard = EnvVarGuard::set("WATCHMAN_SOCK", &sock);
    let result = Connector::new().connect().await;
    match result {
        Err(Error::ConnectionError(_)) | Err(Error::Connect { .. }) => {}
        _ => panic!("expected connect error for WATCHMAN_SOCK path"),
    }
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn falls_back_to_watchman_output_encoding_get_sockname() {
    let _guard = env_test_lock();
    let fake_sock = temp_path("fallback.sock");
    let script = temp_path("watchman-fake");
    let args_log = temp_path("fallback.args");
    let payload = serde_bser::ser::serialize(
        Vec::new(),
        serde_json::json!({"version":"<version>","sockname": fake_sock}),
    )
    .unwrap();
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf '%s\n' \"$*\" > \"{}\"\npython3 - <<'PY'\nimport sys\nsys.stdout.buffer.write(bytes.fromhex('{}'))\nPY\n",
            args_log.display(),
            bytes_to_hex(&payload),
        ),
    )
    .unwrap();
    let mut perms = std::fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script, perms).unwrap();

    let _guard = EnvVarGuard::unset("WATCHMAN_SOCK");
    let result = Connector::new().watchman_cli_path(&script).connect().await;
    match result {
        Err(Error::ConnectionError(_)) | Err(Error::Connect { .. }) => {}
        _ => panic!("expected connect error after get-sockname fallback"),
    }
    let logged_args = std::fs::read_to_string(args_log).unwrap();
    assert_eq!(logged_args.trim(), "--output-encoding bser-v2 get-sockname");
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn discovery_errors_without_sockname() {
    let _guard = env_test_lock();
    let script = temp_path("watchman-missing-sockname");
    let payload =
        serde_bser::ser::serialize(Vec::new(), serde_json::json!({"version":"<version>"})).unwrap();
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\npython3 - <<'PY'\nimport sys\nsys.stdout.buffer.write(bytes.fromhex('{}'))\nPY\n",
            bytes_to_hex(&payload)
        ),
    )
    .unwrap();
    let mut perms = std::fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script, perms).unwrap();

    let _guard = EnvVarGuard::unset("WATCHMAN_SOCK");
    let result = Connector::new().watchman_cli_path(&script).connect().await;
    match result {
        Err(Error::MissingField {
            fieldname, command, ..
        }) => {
            assert_eq!(fieldname, "sockname");
            assert_eq!(command, "get-sockname");
        }
        _ => panic!("expected missing sockname error"),
    }
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn discovery_errors_on_malformed_cli_output() {
    let _guard = env_test_lock();
    let script = temp_path("watchman-malformed-sockname");
    std::fs::write(&script, "#!/bin/sh\nprintf 'not-bser'\n").unwrap();
    let mut perms = std::fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script, perms).unwrap();

    let _guard = EnvVarGuard::unset("WATCHMAN_SOCK");
    let result = Connector::new().watchman_cli_path(&script).connect().await;
    match result {
        Err(Error::ConnectionDiscovery { reason, .. }) => {
            assert!(
                !reason.is_empty(),
                "expected discovery parse failure reason"
            )
        }
        _ => panic!("expected discovery parse error"),
    }
}

fn temp_path(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("watchman-phase2-{}-{}", std::process::id(), name))
}

fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{:02x}", b);
    }
    out
}
