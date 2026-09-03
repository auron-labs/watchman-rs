/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::sync::{Mutex, MutexGuard, OnceLock};

use std::ffi::{OsStr, OsString};
#[cfg(unix)]
use std::fmt::Write as _;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::thread;

#[cfg(unix)]
use watchman::protocol::Encoding;

pub fn env_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

pub fn env_lock_guard() -> MutexGuard<'static, ()> {
    env_lock().lock().unwrap_or_else(|err| err.into_inner())
}

pub struct EnvVarGuard {
    key: &'static str,
    old: Option<OsString>,
}

impl EnvVarGuard {
    #[allow(dead_code)]
    pub fn set<V: AsRef<OsStr>>(key: &'static str, value: V) -> Self {
        let old = std::env::var_os(key);
        unsafe { std::env::set_var(key, value) };
        Self { key, old }
    }

    pub fn unset(key: &'static str) -> Self {
        let old = std::env::var_os(key);
        unsafe { std::env::remove_var(key) };
        Self { key, old }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        match self.old.as_ref() {
            Some(value) => unsafe { std::env::set_var(self.key, value) },
            None => unsafe { std::env::remove_var(self.key) },
        }
    }
}

#[cfg(unix)]
#[derive(Clone, Copy)]
pub enum DebugStatusBehavior {
    Success,
    Fail,
    FailWithSensitiveOutput,
}

#[cfg(unix)]
#[derive(Clone, Copy)]
pub enum WatcherKind {
    Inotify,
    #[allow(dead_code)]
    Eden,
}

#[cfg(unix)]
impl WatcherKind {
    fn as_str(self) -> &'static str {
        match self {
            WatcherKind::Inotify => "inotify",
            WatcherKind::Eden => "eden",
        }
    }
}

pub fn temp_path(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "watchman-diag-test-{}-{}",
        std::process::id(),
        name
    ));
    let _ = fs::remove_dir_all(&path);
    let _ = fs::remove_file(&path);
    path
}

#[cfg(windows)]
pub fn named_pipe_path(name: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    PathBuf::from(format!(
        r"\\.\pipe\watchman-rs-test-{name}-{}-{id}",
        std::process::id()
    ))
}

#[cfg(unix)]
pub fn wait_for_socket(sock: &Path) {
    for _ in 0..50 {
        if sock.exists() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("socket was not created: {}", sock.display());
}

#[cfg(unix)]
pub fn write_fake_watchman_cli(
    cli: &Path,
    sock: &Path,
    args_log: &Path,
    debug_status: DebugStatusBehavior,
) {
    let payload = serde_bser::ser::serialize(
        Vec::new(),
        serde_json::json!({"version":"<version>","sockname": sock}),
    )
    .unwrap();
    let debug_status_snippet = match debug_status {
        DebugStatusBehavior::Success => {
            "printf 'status: ok from fake cli\\nthreads: 2\\n'\nexit 0\n"
        }
        DebugStatusBehavior::Fail => "printf 'debug-status probe failed\\n' >&2\nexit 7\n",
        DebugStatusBehavior::FailWithSensitiveOutput => {
            "printf 'token=abc123\\nkeep=visible\\ncredentials: top-secret\\npath=/home/identifying-user/project\\n'\nprintf '{\"cookie\":\"crumb\",\"safe\":\"stderr ok\",\"path\":\"/srv/private/config.json\"}\\n' >&2\nexit 7\n"
        }
    };
    fs::write(
        cli,
        format!(
            "#!/bin/sh\nprintf '%s\n' \"$*\" >> \"{}\"\nif [ \"$1\" = \"--output-encoding\" ] && [ \"$2\" = \"bser-v2\" ] && [ \"$3\" = \"get-sockname\" ]; then\npython3 - <<'PY'\nimport sys\nsys.stdout.buffer.write(bytes.fromhex('{}'))\nPY\nexit 0\nfi\nif [ \"$1\" = \"--pretty\" ] && [ \"$2\" = \"debug-status\" ]; then\n{}fi\nprintf 'unexpected args: %s\\n' \"$*\" >&2\nexit 1\n",
            args_log.display(),
            bytes_to_hex(&payload),
            debug_status_snippet,
        ),
    )
    .unwrap();
    let mut perms = fs::metadata(cli).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(cli, perms).unwrap();
}

#[cfg(unix)]
pub fn spawn_server(
    sock: &Path,
    root: &Path,
    watcher: WatcherKind,
    expected_requests: usize,
) -> thread::JoinHandle<()> {
    let sock = sock.to_path_buf();
    let root = root.to_path_buf();
    thread::spawn(move || {
        let listener = UnixListener::bind(&sock).unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        for _ in 0..expected_requests {
            let mut buf = vec![0; 64 * 1024];
            let n = std::io::Read::read(&mut stream, &mut buf).unwrap();
            if n == 0 {
                break;
            }
            buf.truncate(n);
            let request: Vec<serde_bser::value::Value> = serde_bser::from_slice(&buf).unwrap();
            let command = match request.first() {
                Some(serde_bser::value::Value::ByteString(command)) => {
                    std::str::from_utf8(command.as_ref()).unwrap()
                }
                Some(serde_bser::value::Value::Utf8String(command)) => command.as_str(),
                other => panic!("unexpected request command: {other:?}"),
            };
            let envelopes = match command {
                "version" => vec![serde_json::json!({"version": "0.1.0"})],
                "watch-list" => vec![serde_json::json!({"version": "0.1.0", "roots": [root]})],
                "watch-project" => vec![serde_json::json!({
                    "version": "0.1.0",
                    "watch": root,
                    "watcher": watcher.as_str(),
                })],
                "get-config" => vec![serde_json::json!({
                    "version": "0.1.0",
                    "config": {"ignore_dirs": ["buck-out"]}
                })],
                "debug-get-subscriptions" => vec![serde_json::json!({
                    "version": "0.1.0",
                    "root": root,
                    "subscriptions": [{"name": "sub-main", "deferred": false}],
                    "unilateral_info": {"queued": 0}
                })],
                "debug-get-asserted-states" => vec![serde_json::json!({
                    "version": "0.1.0",
                    "root": root,
                    "states": ["busy"]
                })],
                "debug-contenthash" => vec![serde_json::json!({
                    "version": "0.1.0",
                    "items": 1,
                    "maxItems": 256,
                    "hits": 2,
                    "misses": 3,
                    "evictions": 0
                })],
                "debug-symlink-target-cache" => vec![serde_json::json!({
                    "version": "0.1.0",
                    "items": 0,
                    "maxItems": 256,
                    "hits": 0,
                    "misses": 1,
                    "evictions": 0
                })],
                "query" => vec![diag_query_result(&root)],
                other => panic!("unexpected request: {other}"),
            };
            for envelope in envelopes {
                match Encoding::BserV2 {
                    Encoding::Json => unreachable!(),
                    Encoding::BserV1 | Encoding::BserV2 => {
                        let bytes = serde_bser::ser::serialize(Vec::new(), &envelope).unwrap();
                        std::io::Write::write_all(&mut stream, &bytes).unwrap();
                    }
                }
            }
        }
    })
}

#[cfg(unix)]
fn diag_query_result(root: &Path) -> serde_json::Value {
    let hello = query_file_entry(root, "hello.txt");
    let config = query_file_entry(root, ".watchmanconfig");

    serde_json::json!({
        "version": "0.1.0",
        "is_fresh_instance": true,
        "clock": "c:0:1",
        "files": [hello, config],
    })
}

#[cfg(unix)]
fn query_file_entry(root: &Path, name: &str) -> serde_json::Value {
    let metadata = fs::metadata(root.join(name)).unwrap();
    #[cfg(unix)]
    let inode = std::os::unix::fs::MetadataExt::ino(&metadata);
    #[cfg(not(unix))]
    let inode = 0;
    #[cfg(unix)]
    let mode = std::os::unix::fs::MetadataExt::mode(&metadata) as u64;
    #[cfg(not(unix))]
    let mode = 0;
    #[cfg(unix)]
    let mtime = std::os::unix::fs::MetadataExt::mtime(&metadata);
    #[cfg(not(unix))]
    let mtime = 0;

    serde_json::json!({
        "name": name,
        "mode": mode,
        "size": metadata.len(),
        "mtime": mtime,
        "oclock": "c:0:1",
        "ino": inode,
    })
}

#[cfg(unix)]
fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(&mut out, "{:02x}", b);
    }
    out
}
