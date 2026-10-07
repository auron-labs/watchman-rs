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
use watchman::pdu::ClockSpec;
use watchman::protocol::Encoding;
use watchman::protocol::ProtocolState;

#[tokio::test]
async fn rust_daemon_phase3_resolve_root_and_clock() {
    let root = temp_path("project-root");
    let child = root.join("subdir");
    fs::create_dir_all(&child).unwrap();
    fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

    let sock = temp_path("sock");
    let _ = fs::remove_file(&sock);
    let server = spawn_server(&sock, 4);
    wait_for_socket(&sock);

    let client = Connector::new()
        .unix_domain_socket(&sock)
        .connect()
        .await
        .unwrap();
    let resolved = client
        .resolve_root(CanonicalPath::canonicalize(&child).unwrap())
        .await
        .unwrap();

    assert_eq!(
        resolved.project_root(),
        fs::canonicalize(&root).unwrap().as_path()
    );
    assert_eq!(resolved.project_relative_path(), Some(Path::new("subdir")));

    let clock = client
        .clock(&resolved, watchman::pdu::SyncTimeout::DisableCookie)
        .await
        .unwrap();
    match clock {
        ClockSpec::StringClock(clock) => assert!(clock.starts_with("c:")),
        other => panic!("unexpected clock: {other:?}"),
    }

    let deleted: serde_json::Value = client
        .generic_request(("watch-del", resolved.project_root().to_path_buf()))
        .await
        .unwrap();
    assert_eq!(deleted["watch-del"], true);

    let watch_list = client.watch_list().await.unwrap();
    assert!(watch_list.roots.is_empty());

    server.join().unwrap();
}

fn spawn_server(sock: &Path, expected_requests: usize) -> thread::JoinHandle<()> {
    // Bind and listen before spawning the accept loop. Rust's `UnixListener`
    // creates the socket file during `bind`, before `listen` enables
    // connections, so binding inside the thread leaves a window where a client
    // that observes the file can still get `ECONNREFUSED`. Binding here makes
    // the observed socket immediately connectable.
    let listener = UnixListener::bind(sock).unwrap();
    thread::spawn(move || {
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
        let envelopes = state.handle_request(&request, "/tmp/rust-phase3.sock");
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
        "watchman-client-phase3-{}-{}",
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
