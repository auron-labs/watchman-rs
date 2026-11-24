/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(test)]
#![cfg(unix)]

use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use watchman::fields::NameOnly;
use watchman::pdu::{Clock, ClockSpec, QueryRequestCommon, SyncTimeout};
use watchman::protocol::ProtocolState;
use watchman::watcher::WatcherOutcome;

mod common;

#[tokio::test]
async fn resolve_root_reports_project_identity_for_nested_path() {
    let dir = common::tempdir();
    let root = common::marked_dir(&dir.path().join("root"));
    let nested = root.join("nested");
    fs::create_dir(&nested).unwrap();

    let sock = dir.path().join("sock");
    let server = common::spawn_state_server(&sock, ProtocolState::default());
    let (client, resolved) = common::connect_and_resolve(&sock, &nested).await;

    assert_eq!(resolved.project_root(), root.as_path());
    assert_eq!(resolved.path(), nested);
    assert_eq!(resolved.project_relative_path(), Some(Path::new("nested")));
    assert_eq!(resolved.watcher(), common::PLATFORM_WATCHER);

    drop(client);
    server.finished().await;
}

#[tokio::test]
async fn clock_is_available_and_watch_del_empties_the_watch_list() {
    let dir = common::tempdir();
    let root = common::marked_dir(&dir.path().join("root"));

    let sock = dir.path().join("sock");
    let server = common::spawn_state_server(&sock, ProtocolState::default());

    let (client, resolved) = common::connect_and_resolve(&sock, &root).await;

    match client
        .clock(&resolved, SyncTimeout::DisableCookie)
        .await
        .unwrap()
    {
        ClockSpec::StringClock(clock) => assert!(clock.starts_with("c:")),
        other @ ClockSpec::UnixTimestamp(_) => panic!("unexpected clock: {other:?}"),
    }

    let deleted: serde_json::Value = client
        .generic_request(("watch-del", resolved.project_root().to_path_buf()))
        .await
        .unwrap();
    assert_eq!(deleted["watch-del"], true);

    let watch_list = client.watch_list().await.unwrap();
    assert_eq!(watch_list.roots, [] as [std::path::PathBuf; 0]);

    drop(client);
    server.finished().await;
}

#[tokio::test]
async fn recrawl_with_stale_clock_rebuilds_the_query_from_disk() {
    let dir = common::tempdir();
    let root = common::marked_dir(&dir.path().join("root"));
    fs::write(root.join("before.txt"), b"before").unwrap();

    let sock = dir.path().join("sock");
    let state = Arc::new(Mutex::new(ProtocolState::default()));
    let server = common::spawn_shared_state_server(&sock, Arc::clone(&state));

    let (client, resolved) = common::connect_and_resolve(&sock, &root).await;
    // The marker only anchors root discovery; remove it so the recrawl result
    // contains just the tracked text files.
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
    assert!(state.lock().unwrap().apply_watcher_outcome(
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
    assert_eq!(files[0].name.as_path(), Path::new("after.txt"));

    drop(client);
    server.finished().await;
}

#[tokio::test]
async fn canceled_root_disappears_from_the_watch_list() {
    let dir = common::tempdir();
    let root = common::marked_dir(&dir.path().join("root"));

    let sock = dir.path().join("sock");
    let state = Arc::new(Mutex::new(ProtocolState::default()));
    let server = common::spawn_shared_state_server(&sock, Arc::clone(&state));

    let (client, _) = common::connect_and_resolve(&sock, &root).await;
    assert!(client.watch_list().await.unwrap().roots.contains(&root));

    assert!(
        state
            .lock()
            .unwrap()
            .apply_watcher_outcome(&root, WatcherOutcome::CancelRoot)
    );

    let watch_list = client.watch_list().await.unwrap();
    assert!(!watch_list.roots.contains(&root));

    drop(client);
    server.finished().await;
}
