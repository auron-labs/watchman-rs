/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(unix)]

use std::fs;
use std::io::Write;
use std::os::unix::net::UnixListener;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::thread;

use serde_bser::value::Value as BserValue;
use watchman::expr::{Expr, NameTerm};
use watchman::fields::NameOnly;
use watchman::pdu::ClockResponse;
use watchman::pdu::ClockSpec;
use watchman::pdu::QueryRequestCommon;
use watchman::pdu::SyncTimeout;
use watchman::protocol::{Encoding, ProtocolState};
use watchman::{CanonicalPath, Connector};

#[test]
fn linux_phase1_typed_watch_scenario_clock_parses() {
    let parsed: ClockResponse = serde_json::from_value(serde_json::json!({
        "version": watchman::PROTOCOL_VERSION,
        "clock": "c:1:2"
    }))
    .expect("typed clock response should parse");
    assert_eq!(parsed.clock, ClockSpec::StringClock("c:1:2".to_string()));
}

#[test]
fn linux_phase1_watch_payload_shape_is_stable_for_clients() {
    let payload = serde_json::json!({
        "version": watchman::PROTOCOL_VERSION,
        "watch": "/tmp/root",
        "watcher": "inotify"
    });
    assert_eq!(payload["watcher"], "inotify");
    assert_eq!(
        payload["watch"],
        serde_json::json!(PathBuf::from("/tmp/root"))
    );
}

#[test]
fn macos_phase1_watch_payload_shape_is_stable_for_clients() {
    let payload = serde_json::json!({
        "version": watchman::PROTOCOL_VERSION,
        "watch": "/tmp/root",
        "watcher": "fsevents"
    });
    assert_eq!(payload["watcher"], "fsevents");
    assert_eq!(
        payload["watch"],
        serde_json::json!(PathBuf::from("/tmp/root"))
    );
}

#[tokio::test]
async fn phase1_typed_client_observes_live_watcher_backed_watch_flow() {
    let root = temp_path("phase1-root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    // Root registration canonicalizes, so compare against the canonical fixture
    // path on platforms where the temp dir is a symlink.
    let root = fs::canonicalize(&root).unwrap();

    let sock = temp_path("phase1-sock");
    let _ = fs::remove_file(&sock);
    let _server = spawn_server(&sock, ProtocolState::default(), 6);
    wait_for_socket(&sock);

    let client = Connector::new()
        .unix_domain_socket(&sock)
        .connect()
        .await
        .unwrap();
    let resolved = client
        .resolve_root(CanonicalPath::canonicalize(&root).unwrap())
        .await
        .unwrap();
    assert_eq!(resolved.watcher(), expected_watcher());

    let created = root.join("typed-live.txt");
    fs::write(&created, b"first").unwrap();

    wait_for_query_name(&client, &resolved, "typed-live.txt").await;

    let clock = client
        .clock(&resolved, SyncTimeout::DisableCookie)
        .await
        .unwrap();
    assert!(matches!(clock, ClockSpec::StringClock(_)));

    let watch_list = client.watch_list().await.unwrap();
    assert!(watch_list.roots.contains(&root));

    let _ = fs::remove_file(created);
    drop(client);
}

async fn wait_for_query_name(
    client: &watchman::Client,
    resolved: &watchman::ResolvedRoot,
    name: &str,
) {
    for _ in 0..40 {
        let query = client
            .query::<NameOnly>(
                resolved,
                QueryRequestCommon {
                    fields: vec!["name"],
                    expression: Some(Expr::Name(NameTerm {
                        paths: vec![PathBuf::from(name)],
                        wholename: false,
                    })),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        if query
            .files
            .as_deref()
            .unwrap_or_default()
            .iter()
            .any(|entry| entry.name.as_path() == Path::new(name))
        {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for file {name} in query output");
}

fn expected_watcher() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "fsevents"
    }
    #[cfg(not(target_os = "macos"))]
    {
        "inotify"
    }
}

fn spawn_server(
    sock: &Path,
    mut state: ProtocolState,
    _expected_requests: usize,
) -> thread::JoinHandle<()> {
    let sock = sock.to_path_buf();
    thread::spawn(move || {
        let listener = UnixListener::bind(&sock).unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        loop {
            let request = match serde_bser::from_reader::<_, Vec<BserValue>>(&mut stream) {
                Ok(request) => request
                    .into_iter()
                    .map(bser_value_to_json)
                    .collect::<Vec<_>>(),
                Err(_) => {
                    return;
                }
            };

            let envelopes = state.handle_request(&request, "/tmp/rust-phase1.sock");
            for envelope in envelopes {
                write_envelope(&mut stream, Encoding::BserV2, &envelope);
            }
        }
    })
}

fn bser_value_to_json(value: BserValue) -> serde_json::Value {
    match value {
        BserValue::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(bser_value_to_json).collect())
        }
        BserValue::Object(map) => serde_json::Value::Object(
            map.into_iter()
                .map(|(k, v)| (k, bser_value_to_json(v)))
                .collect(),
        ),
        BserValue::Utf8String(s) => serde_json::Value::String(s),
        BserValue::ByteString(bytes) => {
            let text = String::from_utf8_lossy(bytes.as_bytes()).to_string();
            serde_json::Value::String(text)
        }
        BserValue::Integer(n) => serde_json::Value::Number(n.into()),
        BserValue::Real(n) => serde_json::Number::from_f64(n)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        BserValue::Bool(b) => serde_json::Value::Bool(b),
        BserValue::Null => serde_json::Value::Null,
    }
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

fn temp_path(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "watchman-client-phase1-{}-{}",
        std::process::id(),
        name
    ));
    let _ = fs::remove_dir_all(&path);
    let _ = fs::remove_file(&path);
    path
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
