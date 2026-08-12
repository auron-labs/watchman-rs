#[cfg(unix)]
use std::ffi::{OsStr, OsString};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::{Mutex, MutexGuard, OnceLock};
#[cfg(unix)]
use watchman_client::{Connector, Endpoint, Error};

#[cfg(unix)]
struct EnvVarGuard {
    key: &'static str,
    old: Option<OsString>,
}

#[cfg(unix)]
impl EnvVarGuard {
    fn set(key: &'static str, value: impl AsRef<OsStr>) -> Self {
        let old = std::env::var_os(key);
        unsafe { std::env::set_var(key, value) };
        Self { key, old }
    }

    fn unset(key: &'static str) -> Self {
        let old = std::env::var_os(key);
        unsafe { std::env::remove_var(key) };
        Self { key, old }
    }
}

#[cfg(unix)]
impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        match self.old.as_ref() {
            Some(value) => unsafe { std::env::set_var(self.key, value) },
            None => unsafe { std::env::remove_var(self.key) },
        }
    }
}

#[cfg(unix)]
fn environment_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|error| {
            // A prior test may have failed while holding the lock, but its
            // environment guard still restored the process environment during
            // unwinding. Continue serializing the remaining tests.
            error.into_inner()
        })
}

#[cfg(unix)]
struct TempDir(PathBuf);

#[cfg(unix)]
impl TempDir {
    fn new(label: &str) -> Self {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time should be after the Unix epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "watchman-client-{label}-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create test directory");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

#[cfg(unix)]
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
fn write_discovery_cli(path: &Path, response: serde_json::Value) {
    let payload = serde_bser::ser::serialize(Vec::new(), response).expect("serialize response");
    let payload_hex = payload
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    std::fs::write(
        path,
        format!(
            "#!/bin/sh\npython3 - <<'PY'\nimport sys\nsys.stdout.buffer.write(bytes.fromhex('{payload_hex}'))\nPY\n"
        ),
    )
    .expect("write discovery executable");
    let mut permissions = std::fs::metadata(path)
        .expect("read discovery executable metadata")
        .permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(path, permissions).expect("make discovery executable executable");
}

#[cfg(unix)]
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn explicit_endpoint_overrides_captured_watchman_sock() {
    let _lock = environment_lock();
    let _sock = EnvVarGuard::set("WATCHMAN_SOCK", "/tmp/from-environment.sock");
    let explicit = PathBuf::from("/tmp/from-explicit-endpoint.sock");

    let endpoint = Connector::new()
        .endpoint(Endpoint::UnixSocket(explicit.clone()))
        .watchman_cli_path("/does/not/exist")
        .resolve_endpoint()
        .await
        .expect("explicit endpoint should bypass all discovery");

    assert_eq!(endpoint, Endpoint::UnixSocket(explicit));
}

#[cfg(unix)]
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn captured_watchman_sock_overrides_explicit_discovery_cli() {
    let _lock = environment_lock();
    let sock = PathBuf::from("/tmp/from-environment.sock");
    let _sock = EnvVarGuard::set("WATCHMAN_SOCK", &sock);

    let endpoint = Connector::new()
        .watchman_cli_path("/does/not/exist")
        .resolve_endpoint()
        .await
        .expect("captured WATCHMAN_SOCK should bypass CLI discovery");

    assert_eq!(endpoint, Endpoint::UnixSocket(sock));
}

#[cfg(unix)]
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn explicit_cli_uses_the_unix_domain_socket_name() {
    let _lock = environment_lock();
    let _sock = EnvVarGuard::unset("WATCHMAN_SOCK");
    let dir = TempDir::new("explicit-cli");
    let cli = dir.path().join("explicit-watchman");
    write_discovery_cli(
        &cli,
        serde_json::json!({
            "version": "test",
            "unix_domain": "/tmp/from-unix-domain.sock",
        }),
    );

    let endpoint = Connector::new()
        .watchman_cli_path(&cli)
        .resolve_endpoint()
        .await
        .expect("explicit CLI should discover its socket");

    assert_eq!(
        endpoint,
        Endpoint::UnixSocket(PathBuf::from("/tmp/from-unix-domain.sock"))
    );
}

#[cfg(unix)]
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn path_discovery_uses_the_sockname_response_field() {
    let _lock = environment_lock();
    let _sock = EnvVarGuard::unset("WATCHMAN_SOCK");
    let dir = TempDir::new("path-cli");
    write_discovery_cli(
        &dir.path().join("watchman"),
        serde_json::json!({
            "version": "test",
            "sockname": "/tmp/from-sockname.sock",
        }),
    );
    let old_path = std::env::var_os("PATH").expect("PATH should be set for the test");
    let path = std::env::join_paths(
        std::iter::once(dir.path().to_path_buf()).chain(std::env::split_paths(&old_path)),
    )
    .expect("test PATH should be valid");
    let _path = EnvVarGuard::set("PATH", path);

    let endpoint = Connector::new()
        .resolve_endpoint()
        .await
        .expect("PATH watchman should discover its socket");

    assert_eq!(
        endpoint,
        Endpoint::UnixSocket(PathBuf::from("/tmp/from-sockname.sock"))
    );
}

#[cfg(unix)]
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn discovery_error_retains_exit_status_and_stderr() {
    let _lock = environment_lock();
    let _sock = EnvVarGuard::unset("WATCHMAN_SOCK");
    let dir = TempDir::new("cli-error");
    let cli = dir.path().join("failing-watchman");
    std::fs::write(
        &cli,
        "#!/bin/sh\nprintf 'discovery failed\\n' >&2\nexit 23\n",
    )
    .expect("write failing discovery executable");
    let mut permissions = std::fs::metadata(&cli)
        .expect("read failing discovery executable metadata")
        .permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&cli, permissions)
        .expect("make failing discovery executable executable");

    let error = Connector::new()
        .watchman_cli_path(&cli)
        .resolve_endpoint()
        .await
        .expect_err("a non-zero discovery command should fail");

    match error {
        Error::ConnectionDiscovery { reason, stderr, .. } => {
            assert!(
                reason.contains("error code 23"),
                "unexpected reason: {reason}"
            );
            assert_eq!(stderr, "discovery failed\n");
        }
        other => panic!("expected ConnectionDiscovery, got {other:?}"),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn connector_opens_an_explicit_unix_socket() {
    let dir = TempDir::new("unix-connect");
    let socket = dir.path().join("watchman.sock");
    let listener = tokio::net::UnixListener::bind(&socket).expect("bind test Unix socket");

    let client = Connector::default()
        .endpoint(Endpoint::UnixSocket(socket))
        .connect()
        .await
        .expect("connect to explicit Unix socket");
    let (_stream, _) = listener.accept().await.expect("accept client connection");

    drop(client);
}
