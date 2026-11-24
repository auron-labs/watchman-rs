/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(test)]
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};

use watchman::expr::{DirNameTerm, Expr, MatchTerm, NameTerm, PcreTerm, RelOp};
use watchman::fields::NameOnly;
use watchman::pdu::{Clock, ClockSpec, QueryRequestCommon, SubscribeRequest, SyncTimeout};
use watchman::prelude::*;
use watchman::protocol::ProtocolState;

mod common;

const POSITIVE_SYNC_TIMEOUT: std::time::Duration =
    std::time::Duration::from_millis(common::CLOCK_SYNC_TIMEOUT_MS);

#[tokio::test]
async fn stale_since_clock_is_a_fresh_instance() {
    let dir = common::tempdir();
    let root = common::marked_dir(&dir.path().join("root"));
    let sock = dir.path().join("sock");
    let server = common::spawn_state_server(&sock, ProtocolState::default());
    let (client, resolved) = common::connect_and_resolve(&sock, &root).await;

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

    drop(client);
    server.finished().await;
}

#[tokio::test]
async fn null_since_is_fresh_instance() {
    let dir = common::tempdir();
    let root = common::marked_dir(&dir.path().join("root"));
    let sock = dir.path().join("sock");
    let server = common::spawn_state_server(&sock, ProtocolState::default());
    let (client, resolved) = common::connect_and_resolve(&sock, &root).await;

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
    drop(client);
    server.finished().await;
}

#[tokio::test]
async fn subscribe_reports_asserted_states_and_delivers_initial_files() {
    let dir = common::tempdir();
    let root = common::marked_dir(&dir.path().join("root"));
    let sock = dir.path().join("sock");
    let server = common::spawn_state_server(&sock, ProtocolState::default());
    let (client, resolved) = common::connect_and_resolve(&sock, &root).await;

    client
        .state_enter(&resolved, "busy", SyncTimeout::DisableCookie, None)
        .await
        .unwrap();

    let (mut sub, setup) = client
        .subscribe::<NameOnly>(&resolved, SubscribeRequest::default())
        .await
        .unwrap();
    assert_eq!(setup.asserted_states, vec!["busy".to_string()]);

    match sub.next().await.unwrap() {
        watchman::SubscriptionData::FilesChanged(_) => {}
        other => panic!("expected FilesChanged unilateral, got {other:?}"),
    }

    sub.cancel().await.unwrap();
    drop(client);
    server.finished().await;
}

#[tokio::test]
async fn typed_and_raw_query_generators_fields_and_clocks() {
    let dir = common::tempdir();
    let root = common::marked_dir(&dir.path().join("root"));
    fs::create_dir_all(root.join("nested")).unwrap();
    fs::write(root.join("tracked.txt"), b"tracked").unwrap();
    fs::write(root.join("nested/child.rs"), b"child").unwrap();
    std::os::unix::fs::symlink("tracked.txt", root.join("link.txt")).unwrap();
    let sock = dir.path().join("sock");
    let server = common::spawn_state_server(&sock, ProtocolState::default());
    let (client, resolved) = common::connect_and_resolve(&sock, &root).await;

    let query = client
        .query::<NameOnly>(
            &resolved,
            QueryRequestCommon {
                glob: Some(vec!["**/*.rs".to_string()]),
                fields: vec!["name"],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let queried_name: &Path = query.files.as_ref().unwrap()[0].name.as_ref();
    assert_eq!(queried_name, Path::new("nested/child.rs"));
    assert!(matches!(
        query.clock,
        Clock::Spec(ClockSpec::StringClock(_))
    ));

    let filtered = client
        .query::<NameOnly>(
            &resolved,
            QueryRequestCommon {
                glob: Some(vec!["tracked.txt".to_string()]),
                fields: vec!["name"],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let filtered_name: &Path = filtered.files.as_ref().unwrap()[0].name.as_ref();
    assert_eq!(filtered_name, Path::new("tracked.txt"));

    let typed_suffix = client
        .query::<NameOnly>(
            &resolved,
            QueryRequestCommon {
                suffix: Some(vec![PathBuf::from("rs")]),
                fields: vec!["name"],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        typed_suffix.files.as_ref().unwrap()[0].name.as_path(),
        Path::new("nested/child.rs")
    );

    let raw_default: serde_json::Value = client
        .generic_request(vec![
            serde_json::json!("query"),
            serde_json::json!(root.clone()),
            serde_json::json!({}),
        ])
        .await
        .unwrap();
    let first = raw_default["files"].as_array().unwrap()[0]
        .as_object()
        .unwrap();
    assert!(first.contains_key("name"));
    assert!(first.contains_key("exists"));
    assert!(first.contains_key("new"));
    assert!(first.contains_key("size"));
    assert!(first.contains_key("mode"));

    let raw_explicit: serde_json::Value = client
        .generic_request(vec![
            serde_json::json!("query"),
            serde_json::json!(root.clone()),
            serde_json::json!({
                "fields": [
                    "name",
                    "mtime",
                    "mtime_ms",
                    "mtime_us",
                    "mtime_ns",
                    "mtime_f",
                    "ctime",
                    "ctime_ms",
                    "ctime_us",
                    "ctime_ns",
                    "ctime_f",
                    "type",
                    "symlink_target",
                    "content.sha1hex"
                ]
            }),
        ])
        .await
        .unwrap();
    let files = raw_explicit["files"].as_array().unwrap();
    let tracked = files
        .iter()
        .find(|entry| entry["name"] == "tracked.txt")
        .unwrap()
        .as_object()
        .unwrap();
    assert_eq!(tracked["type"], serde_json::json!("f"));
    assert!(tracked["content.sha1hex"].as_str().is_some());
    assert!(tracked["mtime"].is_number());
    assert!(tracked["mtime_ms"].is_number());
    assert!(tracked["mtime_us"].is_number());
    assert!(tracked["mtime_ns"].is_number());
    assert!(tracked["mtime_f"].is_number());
    assert!(tracked["ctime"].is_number());
    assert!(tracked["ctime_ms"].is_number());
    assert!(tracked["ctime_us"].is_number());
    assert!(tracked["ctime_ns"].is_number());
    assert!(tracked["ctime_f"].is_number());

    let link = files
        .iter()
        .find(|entry| entry["name"] == "link.txt")
        .unwrap()
        .as_object()
        .unwrap();
    assert_eq!(link["type"], serde_json::json!("l"));
    assert_eq!(link["symlink_target"], serde_json::json!("tracked.txt"));

    let raw_glob_and_path: serde_json::Value = client
        .generic_request(vec![
            serde_json::json!("query"),
            serde_json::json!(root.clone()),
            serde_json::json!({
                "fields": ["name"],
                "glob": ["**/*.txt"],
                "path": ["nested"]
            }),
        ])
        .await
        .unwrap();
    let names: Vec<String> = raw_glob_and_path["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry.as_str().unwrap().to_string())
        .collect();
    assert!(names.contains(&"nested/child.rs".to_string()));

    let raw_suffix: serde_json::Value = client
        .generic_request(vec![
            serde_json::json!("query"),
            serde_json::json!(root.clone()),
            serde_json::json!({
                "fields": ["name"],
                "suffix": ["txt"]
            }),
        ])
        .await
        .unwrap();
    let suffix_names: Vec<String> = raw_suffix["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry.as_str().unwrap().to_string())
        .collect();
    assert!(suffix_names.contains(&"tracked.txt".to_string()));

    let raw_suffix_glob_conflict: Result<serde_json::Value, watchman::Error> = client
        .generic_request(vec![
            serde_json::json!("query"),
            serde_json::json!(root.clone()),
            serde_json::json!({
                "fields": ["name"],
                "suffix": ["txt"],
                "glob": ["**/*.txt"]
            }),
        ])
        .await;
    let suffix_glob_error = match raw_suffix_glob_conflict.unwrap_err() {
        watchman::Error::WatchmanServerError { message, .. } => message,
        other => panic!("expected WatchmanServerError, got {other:?}"),
    };
    assert!(
        suffix_glob_error.contains("'suffix' cannot be used together with the 'glob' generator")
    );

    let raw_absolute_glob: Result<serde_json::Value, watchman::Error> = client
        .generic_request(vec![
            serde_json::json!("query"),
            serde_json::json!(root.clone()),
            serde_json::json!({
                "fields": ["name"],
                "glob": ["//absolute/*.txt"]
            }),
        ])
        .await;
    let absolute_glob_error = match raw_absolute_glob.unwrap_err() {
        watchman::Error::WatchmanServerError { message, .. } => message,
        other => panic!("expected WatchmanServerError, got {other:?}"),
    };
    assert!(absolute_glob_error.contains("is an absolute path"));

    let clock1 = client
        .clock(&resolved, SyncTimeout::from(POSITIVE_SYNC_TIMEOUT))
        .await
        .unwrap();
    let clock2 = client
        .clock(&resolved, SyncTimeout::from(POSITIVE_SYNC_TIMEOUT))
        .await
        .unwrap();
    assert_ne!(clock1, clock2);

    drop(client);
    server.finished().await;
}

#[tokio::test]
async fn typed_expression_terms_select_files() {
    let dir = common::tempdir();
    let root = common::marked_dir(&dir.path().join("root"));
    fs::create_dir_all(root.join("src/inner")).unwrap();
    fs::write(root.join("src/main.rs"), b"main").unwrap();
    fs::write(root.join("src/inner/helper.TXT"), b"helper").unwrap();
    fs::write(root.join("empty.txt"), b"").unwrap();
    let sock = dir.path().join("sock");
    let server = common::spawn_state_server(&sock, ProtocolState::default());
    let (client, resolved) = common::connect_and_resolve(&sock, &root).await;

    let match_query = client
        .query::<NameOnly>(
            &resolved,
            QueryRequestCommon {
                expression: Some(Expr::Match(MatchTerm {
                    glob: "*.rs".to_string(),
                    ..Default::default()
                })),
                fields: vec!["name"],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let matched: Vec<_> = match_query
        .files
        .as_ref()
        .unwrap()
        .iter()
        .map(|entry| entry.name.as_path().to_path_buf())
        .collect();
    assert_eq!(matched, vec![PathBuf::from("src/main.rs")]);

    let pcre_query = client
        .query::<NameOnly>(
            &resolved,
            QueryRequestCommon {
                expression: Some(Expr::Pcre(PcreTerm {
                    pattern: "helper\\.TXT$".to_string(),
                    wholename: false,
                })),
                fields: vec!["name"],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        pcre_query.files.as_ref().unwrap()[0].name.as_path(),
        Path::new("src/inner/helper.TXT")
    );

    let dirname_query = client
        .query::<NameOnly>(
            &resolved,
            QueryRequestCommon {
                expression: Some(Expr::DirName(DirNameTerm {
                    path: PathBuf::from("src"),
                    depth: Some(RelOp::GreaterOrEqual(1)),
                })),
                fields: vec!["name"],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        dirname_query.files.as_ref().unwrap()[0].name.as_path(),
        Path::new("src/inner/helper.TXT")
    );

    let name_query = client
        .query::<NameOnly>(
            &resolved,
            QueryRequestCommon {
                expression: Some(Expr::Name(NameTerm {
                    paths: vec![PathBuf::from("main.rs")],
                    wholename: false,
                })),
                fields: vec!["name"],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        name_query.files.as_ref().unwrap()[0].name.as_path(),
        Path::new("src/main.rs")
    );

    let size_query = client
        .query::<NameOnly>(
            &resolved,
            QueryRequestCommon {
                expression: Some(Expr::Size(RelOp::Equal(0))),
                fields: vec!["name"],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        size_query.files.as_ref().unwrap()[0].name.as_path(),
        Path::new("empty.txt")
    );

    drop(client);
    server.finished().await;
}

query_result_type! {
    struct TimestampQueryResultFields {
        name: NameField,
        atime_ms: ATimeInMillisecondsField,
        mtime_us: MTimeInMicrosecondsField,
        ctime_ns: CTimeInNanosecondsField,
    }
}

#[tokio::test]
async fn timestamp_fields_deserialize_in_their_suffix_units() {
    let dir = common::tempdir();
    let root = common::marked_dir(&dir.path().join("root"));
    let tracked = fs::File::create(root.join("tracked.txt")).unwrap();
    // 2023-11-14T22:13:20.123456Z
    let epoch_offset = std::time::Duration::new(1_700_000_000, 123_456_000);
    let stamp = std::time::UNIX_EPOCH + epoch_offset;
    tracked
        .set_times(fs::FileTimes::new().set_accessed(stamp).set_modified(stamp))
        .unwrap();
    drop(tracked);
    let sock = dir.path().join("sock");
    let server = common::spawn_state_server(&sock, ProtocolState::default());
    let (client, resolved) = common::connect_and_resolve(&sock, &root).await;

    let result: watchman::pdu::QueryResult<TimestampQueryResultFields> = client
        .query(&resolved, QueryRequestCommon::default())
        .await
        .unwrap();

    let file = result
        .files
        .unwrap()
        .into_iter()
        .find(|file| file.name.to_string_lossy() == "tracked.txt")
        .unwrap();
    assert_eq!(*file.atime_ms, 1_700_000_000_123);
    assert_eq!(*file.mtime_us, 1_700_000_000_123_456);
    // The change time is set by the write above, so it is far later than the stamp.
    assert!(*file.ctime_ns > 1_700_000_000_123_456_000);

    drop(client);
    server.finished().await;
}
