/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! A fake `watchman` CLI and a fake BSER daemon for exercising `watchman diag`
//! against canned responses.

use std::fs;
use std::io::Write as _;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::thread;

use super::write_executable;

/// Writes an executable standing in for the `watchman` CLI. It logs its
/// arguments to `args_log`, answers `get-sockname` with `sock`, and answers
/// `--pretty debug-status` by running the shell snippet `debug_status`.
pub fn write_fake_watchman_cli(cli: &Path, sock: &Path, args_log: &Path, debug_status: &str) {
    let payload = serde_bser::ser::serialize(
        Vec::new(),
        serde_json::json!({"version":"<version>","sockname": sock}),
    )
    .unwrap();
    let payload_path = cli.with_extension("sockname");
    fs::write(&payload_path, payload).unwrap();
    write_executable(
        cli,
        format!(
            "#!/bin/sh\nprintf '%s\n' \"$*\" >> \"{}\"\nif [ \"$1\" = \"--output-encoding\" ] && [ \"$2\" = \"bser-v2\" ] && [ \"$3\" = \"get-sockname\" ]; then\ncat \"{}\"\nexit 0\nfi\nif [ \"$1\" = \"--pretty\" ] && [ \"$2\" = \"debug-status\" ]; then\n{debug_status}fi\nprintf 'unexpected args: %s\\n' \"$*\" >&2\nexit 1\n",
            args_log.display(),
            payload_path.display(),
        ),
    );
}

/// Serves `expected_requests` requests from one connection, reporting
/// `watcher` as the root's backend. The listener is bound before this returns,
/// so clients can connect immediately.
pub fn spawn_server(
    sock: &Path,
    root: &Path,
    watcher: &'static str,
    expected_requests: usize,
) -> thread::JoinHandle<()> {
    let listener = UnixListener::bind(sock).unwrap();
    let root = root.to_path_buf();
    thread::spawn(move || {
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
            if command == "value-distinctions" {
                let envelope = value_distinctions_envelope();
                let bytes = serde_bser::ser::serialize(Vec::new(), &envelope).unwrap();
                stream.write_all(&bytes).unwrap();
                continue;
            }
            let envelopes = match command {
                "version" => vec![serde_json::json!({"version": "0.1.0"})],
                "watch-list" => vec![serde_json::json!({"version": "0.1.0", "roots": [root]})],
                "watch-project" => vec![serde_json::json!({
                    "version": "0.1.0",
                    "watch": root,
                    "watcher": watcher,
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
                let bytes = serde_bser::ser::serialize(Vec::new(), &envelope).unwrap();
                stream.write_all(&bytes).unwrap();
            }
        }
    })
}

fn value_distinctions_envelope() -> serde_bser::value::Value {
    use serde_bser::value::Value as BserValue;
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

fn query_file_entry(root: &Path, name: &str) -> serde_json::Value {
    use std::os::unix::fs::MetadataExt;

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
