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
use std::path::Path;
use std::path::PathBuf;
use std::thread;

use watchman::CanonicalPath;
use watchman::Connector;
use watchman::fields::NameOnly;
use watchman::pdu::{Clock, ClockSpec, QueryRequestCommon, SubscribeRequest, SyncTimeout};
use watchman::protocol::Encoding;
use watchman::protocol::ProtocolState;

#[tokio::test]
async fn rust_daemon_phase4_query_and_clock_contract() {
    let root = temp_path("project-root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

    let sock = temp_path("sock");
    let _ = fs::remove_file(&sock);
    let server = spawn_server(&sock, 3);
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

    let query: watchman::pdu::QueryResult<NameOnly> = client
        .query(
            &resolved,
            QueryRequestCommon {
                since: Some(Clock::Spec(ClockSpec::StringClock("c:0:0:0:0".to_string()))),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert!(query.is_fresh_instance);
    match query.clock {
        Clock::Spec(ClockSpec::StringClock(clock)) => assert!(clock.starts_with("c:")),
        other => panic!("unexpected query clock: {other:?}"),
    }

    let clock = client
        .clock(&resolved, SyncTimeout::DisableCookie)
        .await
        .unwrap();
    match clock {
        ClockSpec::StringClock(clock) => assert!(clock.starts_with("c:")),
        other => panic!("unexpected clock: {other:?}"),
    }

    server.join().unwrap();
}

#[tokio::test]
async fn rust_daemon_phase4_null_since_is_fresh_instance() {
    let root = temp_path("null-since-root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

    let sock = temp_path("null-since-sock");
    let _ = fs::remove_file(&sock);
    let server = spawn_server(&sock, 2);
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

    let query: watchman::pdu::QueryResult<NameOnly> = client
        .query(
            &resolved,
            QueryRequestCommon {
                since: None,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert!(query.is_fresh_instance);
    server.join().unwrap();
}

fn spawn_server(sock: &Path, expected_requests: usize) -> thread::JoinHandle<()> {
    let sock = sock.to_path_buf();
    thread::spawn(move || {
        let listener = UnixListener::bind(&sock).unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        serve_requests(&mut stream, expected_requests);
    })
}

fn serve_requests(stream: &mut StdUnixStream, expected_requests: usize) {
    let mut state = ProtocolState::default();
    for _ in 0..expected_requests {
        let mut buf = vec![0; 64 * 1024];
        let n = stream.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        buf.truncate(n);
        let request: Vec<serde_json::Value> = serde_bser::from_slice(&buf).unwrap();
        let envelopes = state.handle_request(&request, "/tmp/rust-phase4.sock");
        for envelope in envelopes {
            write_envelope(stream, Encoding::BserV2, &envelope);
        }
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
        "watchman-client-phase4-{}-{}",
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

#[tokio::test]
async fn rust_daemon_phase4_subscribe_and_asserted_states_contract() {
    let root = temp_path("sub-root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

    let sock = temp_path("sub-sock");
    let _ = fs::remove_file(&sock);
    let server = spawn_server(&sock, 4);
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

    client
        .state_enter(&resolved, "busy", SyncTimeout::DisableCookie, None)
        .await
        .unwrap();

    let (mut sub, setup) = client
        .subscribe::<NameOnly>(&resolved, SubscribeRequest::default())
        .await
        .unwrap();
    assert_eq!(setup.asserted_states, vec!["busy".to_string()]);

    let evt = sub.next().await.unwrap();
    match evt {
        watchman::SubscriptionData::FilesChanged(_) => {}
        _ => panic!("expected FilesChanged unilateral"),
    }

    sub.cancel().await.unwrap();
    server.join().unwrap();
}
