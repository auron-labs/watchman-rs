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
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;

use watchman::fields::NameOnly;
use watchman::pdu::{Clock, ClockSpec, QueryRequestCommon};
use watchman::protocol::{Encoding, ProtocolState};
use watchman::watcher::WatcherOutcome;
use watchman::{CanonicalPath, Connector};

#[tokio::test]
async fn rust_daemon_phase7_watch_project_preserves_identity_and_resolution_shape() {
    let root = temp_path("watch-project-root");
    fs::create_dir_all(root.join("nested")).unwrap();
    fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    // Root resolution canonicalizes, so the fixture must compare canonical
    // paths on platforms where the temp dir is a symlink.
    let root = fs::canonicalize(&root).unwrap();

    let sock = temp_path("watch-project-sock");
    let _ = fs::remove_file(&sock);
    let server = spawn_server(&sock, ProtocolState::default(), 1);
    wait_for_socket(&sock);

    let client = Connector::new()
        .unix_domain_socket(&sock)
        .connect()
        .await
        .unwrap();
    let resolved = client
        .resolve_root(CanonicalPath::canonicalize(root.join("nested")).unwrap())
        .await
        .unwrap();

    assert_eq!(resolved.project_root(), root.as_path());
    assert_eq!(resolved.path(), root.join("nested"));
    assert_eq!(resolved.project_relative_path(), Some(Path::new("nested")));
    assert_eq!(resolved.watcher(), expected_watcher());

    drop(client);
    server.join().unwrap();
}

#[tokio::test]
async fn rust_daemon_phase7_recrawl_sets_fresh_instance_in_public_query_surface() {
    let root = temp_path("recrawl-root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

    let sock = temp_path("recrawl-sock");
    let _ = fs::remove_file(&sock);
    let state = Arc::new(Mutex::new(ProtocolState::default()));
    let server = spawn_shared_server(&sock, Arc::clone(&state), 3);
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

    let before = client
        .query::<NameOnly>(
            &resolved,
            QueryRequestCommon {
                fields: vec!["name"],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(before.is_fresh_instance);

    assert!(state.lock().unwrap().apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::DesyncedRecrawl {
            reason: "UserDropped".to_string(),
        },
    ));

    let after = client
        .query::<NameOnly>(
            &resolved,
            QueryRequestCommon {
                fields: vec!["name"],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(after.is_fresh_instance);

    drop(client);
    server.join().unwrap();
}

#[tokio::test]
async fn rust_daemon_phase7_stale_clock_recrawl_query_rebuilds_from_disk() {
    let root = temp_path("recrawl-rebuild-root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(root.join("before.txt"), b"before").unwrap();

    let sock = temp_path("recrawl-rebuild-sock");
    let _ = fs::remove_file(&sock);
    let state = Arc::new(Mutex::new(ProtocolState::default()));
    let server = spawn_shared_server(&sock, Arc::clone(&state), 3);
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
    // Keep project discovery inside the fixture, then remove the marker so
    // the recrawl assertion still concerns only the tracked text files.
    fs::remove_file(root.join(".watchmanconfig")).unwrap();
    let initial = client
        .query::<NameOnly>(
            &resolved,
            QueryRequestCommon {
                fields: vec!["name"],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let old_clock = match initial.clock {
        Clock::Spec(ClockSpec::StringClock(clock)) => clock,
        other => panic!("unexpected initial clock: {other:?}"),
    };

    fs::remove_file(root.join("before.txt")).unwrap();
    fs::write(root.join("after.txt"), b"after").unwrap();
    assert!(state.lock().unwrap().apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::DesyncedRecrawl {
            reason: "lost deletion".to_string(),
        },
    ));

    let recovered = client
        .query::<NameOnly>(
            &resolved,
            QueryRequestCommon {
                fields: vec!["name"],
                since: Some(Clock::Spec(ClockSpec::StringClock(old_clock))),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(recovered.is_fresh_instance);
    let files = recovered.files.unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].name.as_path(), std::path::Path::new("after.txt"));

    drop(client);
    server.join().unwrap();
}

#[tokio::test]
async fn rust_daemon_phase7_cancel_root_removes_watch_from_client_surface() {
    let root = temp_path("cancel-root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

    let sock = temp_path("cancel-sock");
    let _ = fs::remove_file(&sock);
    let state = Arc::new(Mutex::new(ProtocolState::default()));
    let server = spawn_shared_server(&sock, Arc::clone(&state), 2);
    wait_for_socket(&sock);

    let client = Connector::new()
        .unix_domain_socket(&sock)
        .connect()
        .await
        .unwrap();
    let _resolved = client
        .resolve_root(CanonicalPath::canonicalize(&root).unwrap())
        .await
        .unwrap();

    assert!(
        state
            .lock()
            .unwrap()
            .apply_watcher_outcome_for_test(&root, WatcherOutcome::CancelRoot,)
    );

    let watch_list = client.watch_list().await.unwrap();
    assert!(!watch_list.roots.contains(&root));

    drop(client);
    server.join().unwrap();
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
    expected_requests: usize,
) -> thread::JoinHandle<()> {
    let sock = sock.to_path_buf();
    thread::spawn(move || {
        let listener = UnixListener::bind(&sock).unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        for _ in 0..expected_requests {
            let mut buf = vec![0; 64 * 1024];
            let n = stream.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            buf.truncate(n);
            let request: Vec<serde_json::Value> = serde_bser::from_slice(&buf).unwrap();
            let envelopes = state.handle_request(&request, "/tmp/rust-phase7.sock");
            for envelope in envelopes {
                write_envelope(&mut stream, Encoding::BserV2, &envelope);
            }
        }
    })
}

fn spawn_shared_server(
    sock: &Path,
    state: Arc<Mutex<ProtocolState>>,
    expected_requests: usize,
) -> thread::JoinHandle<()> {
    let sock = sock.to_path_buf();
    thread::spawn(move || {
        let listener = UnixListener::bind(&sock).unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        for _ in 0..expected_requests {
            let mut buf = vec![0; 64 * 1024];
            let n = stream.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            buf.truncate(n);
            let request: Vec<serde_json::Value> = serde_bser::from_slice(&buf).unwrap();
            let envelopes = state
                .lock()
                .unwrap()
                .handle_request(&request, "/tmp/rust-phase7.sock");
            for envelope in envelopes {
                write_envelope(&mut stream, Encoding::BserV2, &envelope);
            }
        }
    })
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
        "watchman-client-phase7-{}-{}",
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
