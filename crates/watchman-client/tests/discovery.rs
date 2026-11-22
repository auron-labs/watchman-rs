#![cfg(test)]
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use tempfile::TempDir;
use tokio::sync::{Mutex, MutexGuard};
use watchman_client::{Connector, Endpoint, Error};

/// Held by each [`FakeCli`] from before its script is written until the test
/// ends. Exec fails with ETXTBSY while any forked child still holds the
/// script's write descriptor, so no test may fork while another writes.
static EXEC_SERIAL: Mutex<()> = Mutex::const_new(());

/// Writes an executable that records its arguments, replays `stdout` and
/// `stderr` byte for byte, and exits with `exit_status`. The payloads sit in
/// sibling files so binary BSER needs no shell quoting.
struct FakeCli {
    _dir: TempDir,
    path: PathBuf,
    _serial: MutexGuard<'static, ()>,
}

impl FakeCli {
    async fn new(name: &str, stdout: &[u8], stderr: &[u8], exit_status: i32) -> Self {
        let serial = EXEC_SERIAL.lock().await;
        let dir = TempDir::with_prefix("wc-").expect("create test directory");
        let path = dir.path().join(name);
        std::fs::write(sibling(&path, "stdout"), stdout).expect("write stdout payload");
        std::fs::write(sibling(&path, "stderr"), stderr).expect("write stderr payload");
        std::fs::write(
            &path,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" > \"$0.args\"\ncat \"$0.stdout\"\ncat \"$0.stderr\" >&2\nexit {exit_status}\n"
            ),
        )
        .expect("write discovery executable");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("make discovery executable executable");
        Self {
            _dir: dir,
            path,
            _serial: serial,
        }
    }

    async fn replying(name: &str, response: serde_json::Value) -> Self {
        let payload = serde_bser::ser::serialize(Vec::new(), response).expect("serialize response");
        Self::new(name, &payload, &[], 0).await
    }

    fn recorded_args(&self) -> String {
        std::fs::read_to_string(sibling(&self.path, "args"))
            .expect("read recorded arguments")
            .trim_end()
            .to_owned()
    }
}

fn sibling(path: &Path, extension: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".");
    name.push(extension);
    PathBuf::from(name)
}

#[tokio::test]
async fn explicit_endpoint_overrides_captured_watchman_sock() {
    let explicit = PathBuf::from("/tmp/from-explicit-endpoint.sock");

    let endpoint = temp_env::async_with_vars(
        [("WATCHMAN_SOCK", Some("/tmp/from-environment.sock"))],
        async {
            Connector::new()
                .endpoint(Endpoint::UnixSocket(explicit.clone()))
                .watchman_cli_path("/does/not/exist")
                .resolve_endpoint()
                .await
        },
    )
    .await
    .expect("explicit endpoint should bypass all discovery");

    assert_eq!(endpoint, Endpoint::UnixSocket(explicit));
}

#[tokio::test]
async fn captured_watchman_sock_overrides_explicit_discovery_cli() {
    let sock = PathBuf::from("/tmp/from-environment.sock");

    let endpoint = temp_env::async_with_vars([("WATCHMAN_SOCK", Some(&sock))], async {
        Connector::new()
            .watchman_cli_path("/does/not/exist")
            .resolve_endpoint()
            .await
    })
    .await
    .expect("captured WATCHMAN_SOCK should bypass CLI discovery");

    assert_eq!(endpoint, Endpoint::UnixSocket(sock));
}

#[tokio::test]
async fn explicit_cli_prefers_unix_domain_over_sockname() {
    let cli = FakeCli::replying(
        "explicit-watchman",
        serde_json::json!({
            "version": "test",
            "sockname": "/tmp/from-sockname.sock",
            "unix_domain": "/tmp/from-unix-domain.sock",
        }),
    )
    .await;

    let endpoint = Connector::default()
        .watchman_cli_path(&cli.path)
        .resolve_endpoint()
        .await
        .expect("explicit CLI should discover its socket");

    assert_eq!(
        endpoint,
        Endpoint::UnixSocket(PathBuf::from("/tmp/from-unix-domain.sock"))
    );
    assert_eq!(
        cli.recorded_args(),
        "--output-encoding bser-v2 get-sockname"
    );
}

#[tokio::test]
async fn path_discovery_uses_the_sockname_response_field() {
    let cli = FakeCli::replying(
        "watchman",
        serde_json::json!({
            "version": "test",
            "sockname": "/tmp/from-sockname.sock",
        }),
    )
    .await;
    let old_path = std::env::var_os("PATH").expect("PATH should be set for the test");
    let path = std::env::join_paths(
        std::iter::once(cli.path.parent().unwrap().to_path_buf())
            .chain(std::env::split_paths(&old_path)),
    )
    .expect("test PATH should be valid");

    let endpoint = temp_env::async_with_vars([("PATH", Some(path))], async {
        Connector::default().resolve_endpoint().await
    })
    .await
    .expect("PATH watchman should discover its socket");

    assert_eq!(
        endpoint,
        Endpoint::UnixSocket(PathBuf::from("/tmp/from-sockname.sock"))
    );
}

#[tokio::test]
async fn discovery_error_retains_exit_status_and_stderr() {
    let cli = FakeCli::new("failing-watchman", &[], b"discovery stderr secret\n", 23).await;

    let error = Connector::default()
        .watchman_cli_path(&cli.path)
        .resolve_endpoint()
        .await
        .expect_err("a non-zero discovery command should fail");

    let display = error.to_string();
    let debug = format!("{error:?}");

    match error {
        Error::ConnectionDiscovery {
            watchman_path,
            reason,
            status,
            stderr,
        } => {
            assert_eq!(watchman_path, cli.path);
            assert!(
                reason.contains("exited unsuccessfully"),
                "unexpected reason: {reason}"
            );
            assert_eq!(status.and_then(|status| status.code()), Some(23));
            assert_eq!(stderr, "discovery stderr secret\n");
        }
        other => panic!("expected ConnectionDiscovery, got {other:?}"),
    }
    assert!(!display.contains("discovery stderr secret"));
    assert!(!debug.contains("discovery stderr secret"));
    assert!(!debug.contains(&cli.path.display().to_string()));
}

/// Discovery succeeds only when stdout is exactly one BSER frame; the error
/// must not echo the stray bytes or any socket path they carry.
async fn assert_stdout_rejected(stdout: &[u8], must_not_leak: &[&str]) {
    let cli = FakeCli::new("watchman", stdout, &[], 0).await;

    let error = Connector::default()
        .watchman_cli_path(&cli.path)
        .resolve_endpoint()
        .await
        .expect_err("invalid discovery stdout must be rejected");

    let display = error.to_string();
    let debug = format!("{error:?}");
    match error {
        Error::ConnectionDiscovery {
            reason,
            status,
            stderr,
            ..
        } => {
            assert_eq!(
                reason,
                "watchman get-sockname emitted invalid protocol output"
            );
            assert_eq!(status.and_then(|status| status.code()), Some(0));
            assert_eq!(stderr, "");
        }
        other => panic!("expected ConnectionDiscovery, got {other:?}"),
    }
    for leaked in must_not_leak {
        assert!(!display.contains(leaked), "display leaked {leaked}");
        assert!(!debug.contains(leaked), "debug leaked {leaked}");
    }
}

fn sockname_frame() -> Vec<u8> {
    serde_bser::ser::serialize(
        Vec::new(),
        serde_json::json!({"sockname": "/tmp/discovery-secret.sock"}),
    )
    .expect("serialize response")
}

#[tokio::test]
async fn discovery_rejects_stdout_before_a_valid_bser_frame() {
    let mut stdout = b"diagnostic stdout before protocol\n".to_vec();
    stdout.extend(sockname_frame());

    assert_stdout_rejected(
        &stdout,
        &[
            "diagnostic stdout before protocol",
            "/tmp/discovery-secret.sock",
        ],
    )
    .await;
}

#[tokio::test]
async fn discovery_rejects_stdout_after_a_valid_bser_frame() {
    let mut stdout = sockname_frame();
    stdout.extend(b"\ndiagnostic stdout after protocol\n");

    assert_stdout_rejected(
        &stdout,
        &[
            "diagnostic stdout after protocol",
            "/tmp/discovery-secret.sock",
        ],
    )
    .await;
}

#[tokio::test]
async fn discovery_rejects_malformed_stdout() {
    assert_stdout_rejected(b"not a BSER response", &["not a BSER response"]).await;
}

#[tokio::test]
async fn discovery_errors_when_the_response_has_no_sockname() {
    let cli = FakeCli::replying("watchman", serde_json::json!({"version": "test"})).await;

    let error = temp_env::async_with_vars([("WATCHMAN_SOCK", None::<&str>)], async {
        Connector::new()
            .watchman_cli_path(&cli.path)
            .connect()
            .await
    })
    .await
    .err()
    .expect("discovery without a sockname must fail");

    match error {
        Error::MissingField {
            fieldname, command, ..
        } => {
            assert_eq!(fieldname, "sockname");
            assert_eq!(command, "get-sockname");
        }
        other => panic!("expected missing sockname error, got {other:?}"),
    }
}
