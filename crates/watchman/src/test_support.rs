/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Fixtures shared by the crate's unit tests and integration tests. The
//! module is public so integration tests can reach it, but it is not API.
#![expect(
    clippy::unwrap_used,
    reason = "test fixtures fail loudly instead of propagating errors"
)]
#![cfg_attr(
    unix,
    expect(
        clippy::panic,
        reason = "test fixtures fail loudly instead of propagating errors"
    )
)]

pub use watchman_client::test_support::{
    decode_bser, decode_bser_value, decode_hex_fixture, split_bser_frames,
};

pub use env::*;
#[cfg(unix)]
pub use fake_watchman::*;

/// Process-environment control, temporary directories and polling.
mod env {
    use std::ffi::{OsStr, OsString};
    use std::sync::{Mutex, MutexGuard};
    use std::time::{Duration, Instant};

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// Serializes tests that read or mutate process-wide state such as the
    /// environment or the global logger.
    pub fn env_lock() -> MutexGuard<'static, ()> {
        ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Sets or unsets an environment variable until dropped. Hold `env_lock`.
    pub struct EnvVarGuard {
        key: &'static str,
        old: Option<OsString>,
    }

    impl EnvVarGuard {
        pub fn set(key: &'static str, value: impl AsRef<OsStr>) -> Self {
            let old = std::env::var_os(key);
            // SAFETY: callers hold `env_lock`, so no other test thread reads
            // the environment concurrently.
            unsafe { std::env::set_var(key, value) };
            Self { key, old }
        }

        pub fn unset(key: &'static str) -> Self {
            let old = std::env::var_os(key);
            // SAFETY: see `set`.
            unsafe { std::env::remove_var(key) };
            Self { key, old }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            // SAFETY: see `set`.
            match self.old.as_ref() {
                Some(value) => unsafe { std::env::set_var(self.key, value) },
                None => unsafe { std::env::remove_var(self.key) },
            }
        }
    }

    /// A temporary directory with a short path, so Unix socket paths created
    /// inside it stay under the `sun_path` limit.
    pub fn tempdir() -> tempfile::TempDir {
        tempfile::Builder::new().prefix("wm-").tempdir().unwrap()
    }

    /// Polls `condition` until it holds, panicking after `timeout`.
    pub fn wait_until(what: &str, timeout: Duration, mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + timeout;
        while !condition() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// A fake `watchman` CLI and a fake BSER daemon, for tests of the diagnostic
/// commands and of clients that discover and query a daemon.
#[cfg(unix)]
mod fake_watchman {
    use std::fs;
    use std::io::{Read, Write};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::os::unix::net::UnixListener;
    use std::path::{Path, PathBuf};
    use std::thread;

    use serde_bser::value::Value as BserValue;

    pub fn write_executable(path: &Path, script: &str) {
        fs::write(path, script).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// What the fake CLI's `--pretty debug-status` prints and exits with.
    /// The default is a probe that fails with exit status 7.
    pub struct FakeDebugStatus<'a> {
        pub stdout: &'a str,
        pub stderr: &'a str,
        pub exit_code: i32,
    }

    impl Default for FakeDebugStatus<'_> {
        fn default() -> Self {
            Self {
                stdout: "",
                stderr: "debug-status probe failed\n",
                exit_code: 7,
            }
        }
    }

    /// Writes a fake `watchman` CLI in `dir` that answers `get-sockname` with
    /// `sock`, answers `--pretty debug-status` as `debug_status` says, and
    /// appends every invocation's arguments to the returned log file. Returns
    /// the CLI path and the log path.
    pub fn write_fake_watchman_cli(
        dir: &Path,
        sock: &Path,
        debug_status: &FakeDebugStatus<'_>,
    ) -> (PathBuf, PathBuf) {
        let sockname = dir.join("get-sockname.bser");
        let bytes = serde_bser::ser::serialize(
            Vec::new(),
            serde_json::json!({"version": "<version>", "sockname": sock}),
        )
        .unwrap();
        fs::write(&sockname, bytes).unwrap();
        let status_stdout = dir.join("debug-status.stdout");
        fs::write(&status_stdout, debug_status.stdout).unwrap();
        let status_stderr = dir.join("debug-status.stderr");
        fs::write(&status_stderr, debug_status.stderr).unwrap();

        let args_log = dir.join("args.log");
        let cli = dir.join("watchman");
        write_executable(
            &cli,
            &format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$*\" >> '{log}'\n\
                 case \"$*\" in\n\
                 '--output-encoding bser-v2 get-sockname') cat '{sockname}'; exit 0;;\n\
                 '--pretty debug-status') cat '{status_stdout}'; cat '{status_stderr}' >&2; exit {code};;\n\
                 esac\n\
                 echo \"unexpected args: $*\" >&2\n\
                 exit 1\n",
                log = args_log.display(),
                sockname = sockname.display(),
                status_stdout = status_stdout.display(),
                status_stderr = status_stderr.display(),
                code = debug_status.exit_code,
            ),
        );
        (cli, args_log)
    }

    /// Serves up to `expected_requests` BSER v2 requests on `sock` for one
    /// client, answering the commands `watchman diag` and `watchman audit`
    /// issue about a single watched `root` whose files are `hello.txt` and
    /// `.watchmanconfig`, plus `value-distinctions`. The socket is bound and
    /// listening when this returns, so clients may connect immediately.
    pub fn spawn_fake_daemon(
        sock: &Path,
        root: &Path,
        watcher: &str,
        expected_requests: usize,
    ) -> thread::JoinHandle<()> {
        let listener = UnixListener::bind(sock).unwrap();
        let root = root.to_path_buf();
        let watcher = watcher.to_string();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            for _ in 0..expected_requests {
                let mut buf = vec![0; 64 * 1024];
                let n = stream.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                buf.truncate(n);
                let command = request_command(&buf);
                if command == "value-distinctions" {
                    let bytes =
                        serde_bser::ser::serialize(Vec::new(), value_distinctions_envelope())
                            .unwrap();
                    stream.write_all(&bytes).unwrap();
                    continue;
                }
                let response = match command.as_str() {
                    "version" => serde_json::json!({"version": "0.1.0"}),
                    "watch-list" => serde_json::json!({"version": "0.1.0", "roots": [root]}),
                    "watch-project" => serde_json::json!({
                        "version": "0.1.0",
                        "watch": root,
                        "watcher": watcher,
                    }),
                    "get-config" => serde_json::json!({
                        "version": "0.1.0",
                        "config": {"ignore_dirs": ["buck-out"]},
                    }),
                    "debug-get-subscriptions" => serde_json::json!({
                        "version": "0.1.0",
                        "root": root,
                        "subscriptions": [{"name": "sub-main", "deferred": false}],
                        "unilateral_info": {"queued": 0},
                    }),
                    "debug-get-asserted-states" => serde_json::json!({
                        "version": "0.1.0",
                        "root": root,
                        "states": ["busy"],
                    }),
                    "debug-contenthash" => serde_json::json!({
                        "version": "0.1.0",
                        "items": 1,
                        "maxItems": 256,
                        "hits": 2,
                        "misses": 3,
                        "evictions": 0,
                    }),
                    "debug-symlink-target-cache" => serde_json::json!({
                        "version": "0.1.0",
                        "items": 0,
                        "maxItems": 256,
                        "hits": 0,
                        "misses": 1,
                        "evictions": 0,
                    }),
                    "query" => serde_json::json!({
                        "version": "0.1.0",
                        "is_fresh_instance": true,
                        "clock": "c:0:1",
                        "files": [
                            query_file_entry(&root, "hello.txt"),
                            query_file_entry(&root, ".watchmanconfig"),
                        ],
                    }),
                    other => panic!("unexpected request: {other}"),
                };
                write_envelope(&mut stream, &response);
            }
        })
    }

    /// A response whose values exercise every BSER string and array shape a
    /// client must keep apart: text, byte strings, a byte-string-shaped
    /// object, and a key that merely looks like the internal byte-string tag.
    fn value_distinctions_envelope() -> BserValue {
        use std::collections::HashMap;

        let hello_bytes = BserValue::Array(
            b"hello"
                .iter()
                .map(|byte| BserValue::Integer(i64::from(*byte)))
                .collect(),
        );
        BserValue::Object(HashMap::from([
            (
                "version".to_string(),
                BserValue::Utf8String("0.1.0".to_string()),
            ),
            (
                "metadata".to_string(),
                BserValue::Object(HashMap::from([
                    (
                        "text".to_string(),
                        BserValue::Utf8String("hello".to_string()),
                    ),
                    (
                        "bytes".to_string(),
                        BserValue::ByteString(b"hello".to_vec().into()),
                    ),
                    (
                        "tag_shaped".to_string(),
                        BserValue::Object(HashMap::from([("$bytes".to_string(), hello_bytes)])),
                    ),
                    (
                        "\u{0}$bytes".to_string(),
                        BserValue::ByteString(b"raw".to_vec().into()),
                    ),
                ])),
            ),
        ]))
    }

    /// The command name of a BSER-encoded request array.
    pub fn request_command(request: &[u8]) -> String {
        let request: Vec<BserValue> = serde_bser::from_slice(request).unwrap();
        match request.first() {
            Some(BserValue::ByteString(command)) => {
                String::from_utf8(command.as_ref().to_vec()).unwrap()
            }
            Some(BserValue::Utf8String(command)) => command.clone(),
            other => panic!("unexpected request command: {other:?}"),
        }
    }

    pub fn write_envelope(stream: &mut impl Write, envelope: &serde_json::Value) {
        let bytes = serde_bser::ser::serialize(Vec::new(), envelope).unwrap();
        stream.write_all(&bytes).unwrap();
    }

    /// A `query` file entry describing `root/name` as it exists on disk.
    pub fn query_file_entry(root: &Path, name: &str) -> serde_json::Value {
        let metadata = fs::metadata(root.join(name)).unwrap();
        serde_json::json!({
            "name": name,
            "mode": u64::from(metadata.mode()),
            "size": metadata.len(),
            "mtime": metadata.mtime(),
            "oclock": "c:0:1",
            "ino": metadata.ino(),
        })
    }
}
