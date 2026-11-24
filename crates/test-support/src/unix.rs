#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "fixtures fail the calling test by panicking"
)]

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use serde_bser::value::Value as BserValue;

use crate::wait_until_for;

pub fn write_executable(path: &Path, contents: impl AsRef<[u8]>) {
    fs::write(path, contents).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Connects to the socket at `path`, retrying until something accepts.
pub fn connect_unix_stream(path: &Path) -> UnixStream {
    let mut stream = None;
    wait_until_for(
        &format!("{} to accept connections", path.display()),
        Duration::from_secs(10),
        || {
            stream = UnixStream::connect(path).ok();
            stream.is_some()
        },
    );
    stream.unwrap()
}

/// Waits until something accepts connections on `path`. A socket file appears
/// at bind, before the listen call, so existence alone is not readiness.
pub fn wait_for_socket(path: &Path) {
    drop(connect_unix_stream(path));
}

/// An executable standing in for a CLI: it appends its arguments to
/// `<path>.args`, replays `stdout` and `stderr` byte for byte, and exits with
/// `exit_status`. The payloads sit in sibling files so binary BSER needs no
/// shell quoting.
///
/// Exec fails with ETXTBSY while another thread's forked child still holds
/// the script's write descriptor, so tests that spawn processes concurrently
/// with creating a fake CLI must serialize the two.
pub struct FakeCli {
    path: PathBuf,
}

impl FakeCli {
    pub fn write(path: &Path, stdout: &[u8], stderr: &[u8], exit_status: i32) -> Self {
        fs::write(Self::sibling(path, "stdout"), stdout).unwrap();
        fs::write(Self::sibling(path, "stderr"), stderr).unwrap();
        write_executable(
            path,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$0.args\"\ncat \"$0.stdout\"\ncat \"$0.stderr\" >&2\nexit {exit_status}\n"
            ),
        );
        Self {
            path: path.to_path_buf(),
        }
    }

    /// Replays `response` as a BSER v2 frame and exits 0.
    pub fn replying(path: &Path, response: &serde_json::Value) -> Self {
        let payload = serde_bser::serialize(Vec::new(), response).unwrap();
        Self::write(path, &payload, &[], 0)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// One entry per invocation: its arguments joined by spaces.
    pub fn invocations(&self) -> Vec<String> {
        let log = fs::read_to_string(Self::sibling(&self.path, "args")).unwrap_or_default();
        log.lines().map(str::to_owned).collect()
    }

    fn sibling(path: &Path, extension: &str) -> PathBuf {
        let mut name = path.as_os_str().to_owned();
        name.push(".");
        name.push(extension);
        PathBuf::from(name)
    }
}

/// A fake BSER daemon for tests of the diagnostic commands. Serves up to
/// `expected_requests` BSER v2 requests on `sock` for one client, answering
/// the commands `watchman diag` and `watchman audit` issue about a single
/// watched `root` whose files are `hello.txt` and `.watchmanconfig`. The
/// socket is bound and listening when this returns, so clients may connect
/// immediately.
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
                    serde_bser::serialize(Vec::new(), value_distinctions_envelope()).unwrap();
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
                "debug-status" => serde_json::json!({
                    "version": "0.1.0",
                    "connections": 3,
                    "threads": 7,
                    "roots": [{"path": root}],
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
                    "states": [{"name": "busy", "state": "Asserted"}],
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

/// The command name of a BSER-encoded request.
pub fn request_command(request: &[u8]) -> String {
    let request: Vec<BserValue> = serde_bser::from_slice(request).unwrap();
    match request.first() {
        Some(BserValue::ByteString(command)) => String::from_utf8(command.to_vec()).unwrap(),
        Some(BserValue::Utf8String(command)) => command.clone(),
        other => panic!("unexpected request command: {other:?}"),
    }
}

pub fn write_envelope(stream: &mut impl Write, envelope: &serde_json::Value) {
    let bytes = serde_bser::serialize(Vec::new(), envelope).unwrap();
    stream.write_all(&bytes).unwrap();
}

/// A `files` entry describing `root/name` as the daemon would report it.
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

/// A response whose values differ only by BSER string kind: text, bytes, an
/// array of integers, a `$bytes`-shaped object and a key that spells the tag
/// with a NUL prefix.
fn value_distinctions_envelope() -> BserValue {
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
