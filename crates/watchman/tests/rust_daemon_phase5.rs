/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;

use serde_bser::value::Value as BserValue;
use watchman::expr::{DirNameTerm, Expr, MatchTerm, NameTerm, PcreTerm, RelOp};
use watchman::fields::NameOnly;
use watchman::pdu::{
    Clock, ClockSpec, FatClockData, QueryRequestCommon, SavedStateClockData, ScmAwareClockData,
    SyncTimeout, TriggerRequest,
};
use watchman::protocol::{Encoding, ProtocolState};
use watchman::watcher::{FileChange, FileChangeKind, WatcherOutcome};
use watchman::{CanonicalPath, Connector, Value};

#[tokio::test]
async fn rust_daemon_phase5_trigger_lifecycle_contract() {
    let root = temp_path("trigger-root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

    let sock = temp_path("trigger-sock");
    let _ = fs::remove_file(&sock);
    let server = spawn_server(&sock, ProtocolState::default(), 4);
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

    let registered = client
        .register_trigger(
            &resolved,
            TriggerRequest {
                name: "build".to_string(),
                command: vec!["echo".to_string(), "ok".to_string()],
                append_files: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(registered.triggerid, "build");

    let listed = client.list_triggers(&resolved).await.unwrap();
    assert_eq!(listed.triggers[0].name, "build");

    let deleted = client.remove_trigger(&resolved, "build").await.unwrap();
    assert!(deleted.deleted);
    drop(client);
    server.join().unwrap();
}

#[tokio::test]
async fn rust_daemon_phase5_trigger_executes_via_public_registration_contract() {
    let root = temp_path("trigger-exec-root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    let output = root.join("trigger-output.txt");
    let script = write_trigger_script(&root, &output);

    let sock = temp_path("trigger-exec-sock");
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

    let registered = client
        .register_trigger(
            &resolved,
            TriggerRequest {
                name: "record".to_string(),
                command: vec!["/bin/sh".to_string(), script.to_string_lossy().to_string()],
                append_files: true,
                stdin: Some(watchman::pdu::TriggerStdinConfig::NamePerLine),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(registered.disposition, "created");

    let changed = root.join("src/lib.rs");
    fs::create_dir_all(changed.parent().unwrap()).unwrap();
    fs::write(&changed, b"pub fn ready() {}\n").unwrap();
    assert!(state.lock().unwrap().apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: changed,
            kind: FileChangeKind::Create,
        }]),
    ));
    assert!(poll_shared_state_until_settled(&state).is_empty());

    let _ = client
        .query::<NameOnly>(
            &resolved,
            QueryRequestCommon {
                fields: vec!["name"],
                sync_timeout: SyncTimeout::DisableCookie,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert_trigger_output_contains(&output, "src/lib.rs");

    drop(client);
    server.join().unwrap();
}

#[tokio::test]
async fn rust_daemon_phase5_saved_state_query_contract() {
    if !tool_available("git") {
        return;
    }
    let root = temp_path("saved-state-root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    init_git_repo(&root);
    let local_storage = temp_path("saved-state-cache");
    fs::create_dir_all(local_storage.join("demo")).unwrap();

    let sock = temp_path("saved-state-sock");
    let _ = fs::remove_file(&sock);
    let server = spawn_server(&sock, ProtocolState::default(), 2);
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

    let result = client
        .query::<NameOnly>(
            &resolved,
            QueryRequestCommon {
                since: Some(Clock::ScmAware(FatClockData {
                    clock: ClockSpec::StringClock("c:1:0".to_string()),
                    scm: Some(ScmAwareClockData {
                        mergebase: None,
                        mergebase_with: Some("main".to_string()),
                        saved_state: Some(SavedStateClockData {
                            storage: Some("local".to_string()),
                            commit: None,
                            config: Some(Value::Object(HashMap::from([
                                ("project".to_string(), Value::Utf8String("demo".to_string())),
                                (
                                    "local-storage-path".to_string(),
                                    Value::Utf8String(local_storage.display().to_string()),
                                ),
                            ]))),
                        }),
                    }),
                })),
                fields: vec!["name"],
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let saved_state_info = result.saved_state_info.expect("saved-state-info");
    match saved_state_info {
        Value::Object(map) => {
            assert_eq!(
                map.get("error"),
                Some(&Value::Utf8String(
                    "No suitable saved state found".to_string()
                ))
            );
        }
        other => panic!("expected saved-state-info object, got {other:?}"),
    }
    match result.clock {
        Clock::ScmAware(clock) => {
            assert_eq!(clock.scm.unwrap().mergebase_with.as_deref(), Some("main"));
        }
        other => panic!("expected saved-state clock, got {other:?}"),
    }
    drop(client);
    server.join().unwrap();
}

#[tokio::test]
async fn rust_daemon_phase5_restart_preserves_trigger_registration_and_execution() {
    let root = temp_path("trigger-restart-root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    let output = root.join("trigger-restart-output.txt");
    let script = write_trigger_script(&root, &output);
    let statefile = temp_path("trigger-restart-state").join("state.json");

    let sock = temp_path("trigger-restart-sock");
    let _ = fs::remove_file(&sock);
    let server = spawn_server(
        &sock,
        ProtocolState::with_statefile(Some(statefile.clone())),
        2,
    );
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
        .register_trigger(
            &resolved,
            TriggerRequest {
                name: "record-restarted".to_string(),
                command: vec!["/bin/sh".to_string(), script.to_string_lossy().to_string()],
                append_files: true,
                stdin: Some(watchman::pdu::TriggerStdinConfig::NamePerLine),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    drop(client);
    server.join().unwrap();

    let (restored, warnings) = ProtocolState::restore_from_statefile(Some(statefile)).unwrap();
    assert!(
        warnings.is_empty(),
        "unexpected restore warnings: {warnings:?}"
    );

    let restored = Arc::new(Mutex::new(restored));
    let sock = temp_path("trigger-restart-sock-restored");
    let _ = fs::remove_file(&sock);
    let server = spawn_shared_server(&sock, Arc::clone(&restored), 4);
    wait_for_socket(&sock);

    let client = Connector::new()
        .unix_domain_socket(&sock)
        .connect()
        .await
        .unwrap();
    let watch_list = client.watch_list().await.unwrap();
    assert_eq!(
        watch_list.roots,
        vec![std::fs::canonicalize(&root).unwrap()]
    );

    let resolved = client
        .resolve_root(CanonicalPath::canonicalize(&root).unwrap())
        .await
        .unwrap();
    let listed = client.list_triggers(&resolved).await.unwrap();
    assert_eq!(listed.triggers[0].name, "record-restarted");

    let changed = root.join("src/restarted.rs");
    fs::create_dir_all(changed.parent().unwrap()).unwrap();
    fs::write(&changed, b"pub fn restarted() {}\n").unwrap();
    assert!(restored.lock().unwrap().apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: changed,
            kind: FileChangeKind::Create,
        }]),
    ));
    assert!(poll_shared_state_until_settled(&restored).is_empty());
    let _ = client
        .query::<NameOnly>(
            &resolved,
            QueryRequestCommon {
                fields: vec!["name"],
                sync_timeout: SyncTimeout::DisableCookie,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_trigger_output_contains(&output, "src/restarted.rs");

    drop(client);
    server.join().unwrap();
}

#[tokio::test]
async fn rust_daemon_phase5_saved_state_query_and_subscribe_survive_restart() {
    if !tool_available("git") {
        return;
    }
    let root = temp_path("saved-state-restart-root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    init_git_repo(&root);
    let statefile = temp_path("saved-state-restart-state").join("state.json");
    let local_storage = temp_path("saved-state-restart-cache");
    fs::create_dir_all(local_storage.join("demo")).unwrap();

    let sock = temp_path("saved-state-restart-sock");
    let _ = fs::remove_file(&sock);
    let server = spawn_server(
        &sock,
        ProtocolState::with_statefile(Some(statefile.clone())),
        1,
    );
    wait_for_socket(&sock);

    let client = Connector::new()
        .unix_domain_socket(&sock)
        .connect()
        .await
        .unwrap();
    let _ = client
        .resolve_root(CanonicalPath::canonicalize(&root).unwrap())
        .await
        .unwrap();
    drop(client);
    server.join().unwrap();

    let (restored, warnings) = ProtocolState::restore_from_statefile(Some(statefile)).unwrap();
    assert!(
        warnings.is_empty(),
        "unexpected restore warnings: {warnings:?}"
    );

    let restored = Arc::new(Mutex::new(restored));
    let sock = temp_path("saved-state-restart-sock-restored");
    let _ = fs::remove_file(&sock);
    let server = spawn_shared_server(&sock, Arc::clone(&restored), 4);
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

    let result = client
        .query::<NameOnly>(
            &resolved,
            QueryRequestCommon {
                since: Some(saved_state_since_request(
                    "main",
                    &local_storage.display().to_string(),
                )),
                fields: vec!["name"],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_saved_state_contract(&result.saved_state_info, &result.clock, "main");

    let (mut sub, setup) = client
        .subscribe::<NameOnly>(
            &resolved,
            watchman::pdu::SubscribeRequest {
                since: Some(saved_state_since_request(
                    "main",
                    &local_storage.display().to_string(),
                )),
                fields: vec!["name"],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_saved_state_contract(&setup.saved_state_info, &setup.clock, "main");

    match sub.next().await.unwrap() {
        watchman::SubscriptionData::FilesChanged(result) => {
            assert_saved_state_contract(&result.saved_state_info, &result.clock, "main");
        }
        other => panic!("expected FilesChanged unilateral, got {other:?}"),
    }

    sub.cancel().await.unwrap();
    server.join().unwrap();
}

#[tokio::test]
async fn rust_daemon_phase5_query_and_clock_contract() {
    let root = temp_path("query-root");
    fs::create_dir_all(root.join("nested")).unwrap();
    fs::write(root.join("tracked.txt"), b"tracked").unwrap();
    fs::write(root.join("nested/child.rs"), b"child").unwrap();
    fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    std::os::unix::fs::symlink("tracked.txt", root.join("link.txt")).unwrap();

    let sock = temp_path("query-sock");
    let _ = fs::remove_file(&sock);
    let server = spawn_server(&sock, ProtocolState::default(), 12);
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
        .clock(
            &resolved,
            SyncTimeout::from(std::time::Duration::from_millis(1)),
        )
        .await
        .unwrap();
    let clock2 = client
        .clock(
            &resolved,
            SyncTimeout::from(std::time::Duration::from_millis(1)),
        )
        .await
        .unwrap();
    assert_ne!(clock1, clock2);

    drop(client);
    server.join().unwrap();
}

#[tokio::test]
async fn rust_daemon_phase5_sync_timeout_cookie_contract() {
    let root = temp_path("sync-timeout-root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("tracked.txt"), b"tracked").unwrap();
    fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

    let sock = temp_path("sync-timeout-sock");
    let _ = fs::remove_file(&sock);
    let server = spawn_server(&sock, ProtocolState::default(), 6);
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

    let clock_omitted = client.clock(&resolved, SyncTimeout::Default).await.unwrap();
    let clock_disabled = client
        .clock(&resolved, SyncTimeout::DisableCookie)
        .await
        .unwrap();
    let clock_positive = client
        .clock(
            &resolved,
            SyncTimeout::from(std::time::Duration::from_millis(1)),
        )
        .await
        .unwrap();
    assert!(
        matches!(clock_omitted, ClockSpec::StringClock(ref clock) if clock.starts_with("c:")),
        "omitted sync_timeout should still return a clock string"
    );
    assert!(
        matches!(clock_disabled, ClockSpec::StringClock(ref clock) if clock.starts_with("c:")),
        "disabled sync_timeout should still return a clock string"
    );
    assert!(
        matches!(clock_positive, ClockSpec::StringClock(ref clock) if clock.starts_with("c:")),
        "positive sync_timeout should still return a clock string"
    );

    let query_sync_default = client
        .query::<NameOnly>(
            &resolved,
            QueryRequestCommon {
                fields: vec!["name"],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let query_default_cookies = query_sync_default
        .debug
        .as_ref()
        .and_then(|debug| debug.cookie_files.as_ref())
        .expect("query debug.cookie_files missing for default sync");
    assert!(
        !query_default_cookies.is_empty(),
        "default sync should produce cookie files"
    );

    let query_sync_disabled = client
        .query::<NameOnly>(
            &resolved,
            QueryRequestCommon {
                fields: vec!["name"],
                sync_timeout: SyncTimeout::DisableCookie,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let query_disabled_cookies = query_sync_disabled
        .debug
        .as_ref()
        .and_then(|debug| debug.cookie_files.as_ref())
        .expect("query debug.cookie_files missing for disabled sync");
    assert!(
        query_disabled_cookies.is_empty(),
        "disabled sync should produce no cookie files"
    );

    drop(client);
    server.join().unwrap();
}

#[tokio::test]
async fn rust_daemon_phase5_expression_term_contract() {
    let root = temp_path("query-phase5-expression-root");
    fs::create_dir_all(root.join("src/inner")).unwrap();
    fs::write(root.join("src/main.rs"), b"main").unwrap();
    fs::write(root.join("src/inner/helper.TXT"), b"helper").unwrap();
    fs::write(root.join("empty.txt"), b"").unwrap();
    fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

    let sock = temp_path("query-phase5-expression-sock");
    let _ = fs::remove_file(&sock);
    let server = spawn_server(&sock, ProtocolState::default(), 6);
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
    server.join().unwrap();
}

#[tokio::test]
async fn rust_daemon_phase5_timestamp_since_contract() {
    let root = temp_path("query-phase5-since-root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("tracked.txt"), b"tracked").unwrap();
    fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

    let sock = temp_path("query-phase5-since-sock");
    let _ = fs::remove_file(&sock);
    let server = spawn_server(&sock, ProtocolState::default(), 3);
    wait_for_socket(&sock);
    let mut stream = StdUnixStream::connect(&sock).unwrap();

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;

    let _watch = query_raw_on_stream(
        &mut stream,
        vec![serde_json::json!("watch"), serde_json::json!(root.clone())],
    );

    let since_response = query_raw_on_stream(
        &mut stream,
        vec![
            serde_json::json!("query"),
            serde_json::json!(root.clone()),
            serde_json::json!({
                "fields": ["name"],
                "expression": ["since", now, "oclock"],
            }),
        ],
    );
    assert!(
        since_response[0]["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry == "tracked.txt")
    );

    let timestamp_since = query_raw_on_stream(
        &mut stream,
        vec![
            serde_json::json!("query"),
            serde_json::json!(root.clone()),
            serde_json::json!({
                "fields": ["name"],
                "expression": ["since", now, "mtime"],
            }),
        ],
    );
    assert!(
        timestamp_since[0]["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry == "tracked.txt")
    );
    assert!(timestamp_since[0].get("error").is_none());

    server.join().unwrap();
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
            let request = decode_request(&buf);
            let envelopes = state.handle_request(&request, "/tmp/rust-phase5.sock");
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
            let request = decode_request(&buf);
            let envelopes = state
                .lock()
                .unwrap()
                .handle_request(&request, "/tmp/rust-phase5.sock");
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

fn decode_request(buf: &[u8]) -> Vec<serde_json::Value> {
    let request: Vec<BserValue> = serde_bser::from_slice(buf).unwrap();
    request.into_iter().map(convert_bser_value).collect()
}

fn convert_bser_value(value: BserValue) -> serde_json::Value {
    match value {
        BserValue::Array(values) => {
            serde_json::Value::Array(values.into_iter().map(convert_bser_value).collect())
        }
        BserValue::Object(map) => serde_json::Value::Object(
            map.into_iter()
                .map(|(key, value)| (key, convert_bser_value(value)))
                .collect(),
        ),
        BserValue::ByteString(bytes) => {
            serde_json::Value::String(String::from_utf8_lossy(bytes.as_bytes()).into_owned())
        }
        BserValue::Integer(value) => serde_json::json!(value),
        BserValue::Real(value) => serde_json::json!(value),
        BserValue::Bool(value) => serde_json::json!(value),
        BserValue::Null => serde_json::Value::Null,
        BserValue::Utf8String(value) => serde_json::Value::String(value),
    }
}

fn poll_shared_state_until_settled(state: &Arc<Mutex<ProtocolState>>) -> Vec<String> {
    let mut last = Vec::new();
    for _ in 0..10 {
        std::thread::sleep(std::time::Duration::from_millis(10));
        last = state.lock().unwrap().poll_runtime_activity();
    }
    last
}

fn query_raw_on_stream(
    stream: &mut StdUnixStream,
    request: Vec<serde_json::Value>,
) -> Vec<serde_json::Value> {
    let bytes = serde_bser::ser::serialize(Vec::new(), &request).unwrap();
    stream.write_all(&bytes).unwrap();

    let mut buf = vec![0; 64 * 1024];
    let n = stream.read(&mut buf).unwrap();
    buf.truncate(n);
    let envelope: BserValue = serde_bser::from_slice(&buf).unwrap();
    vec![convert_bser_value(envelope)]
}

fn temp_path(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "watchman-client-phase5-{}-{}",
        std::process::id(),
        name
    ));
    let _ = fs::remove_dir_all(&path);
    let _ = fs::remove_file(&path);
    path
}

fn write_trigger_script(root: &Path, output: &Path) -> PathBuf {
    let script = root.join("record-trigger.sh");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf 'args=%s\\n' \"$*\" >> \"{}\"\ncat >> \"{}\"\n",
            output.display(),
            output.display(),
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();
    }
    script
}

fn saved_state_since_request(mergebase_with: &str, local_storage_path: &str) -> Clock {
    Clock::ScmAware(FatClockData {
        clock: ClockSpec::StringClock("c:1:0".to_string()),
        scm: Some(ScmAwareClockData {
            mergebase: None,
            mergebase_with: Some(mergebase_with.to_string()),
            saved_state: Some(SavedStateClockData {
                storage: Some("local".to_string()),
                commit: None,
                config: Some(Value::Object(HashMap::from([
                    ("project".to_string(), Value::Utf8String("demo".to_string())),
                    (
                        "local-storage-path".to_string(),
                        Value::Utf8String(local_storage_path.to_string()),
                    ),
                ]))),
            }),
        }),
    })
}

fn tool_available(program: &str) -> bool {
    Command::new(program).arg("--version").output().is_ok()
}

fn init_git_repo(root: &Path) {
    run(root, "git", &["init", "-b", "main"]);
    run(
        root,
        "git",
        &["config", "user.email", "watchman@example.com"],
    );
    run(root, "git", &["config", "user.name", "Watchman Test"]);
    run(root, "git", &["add", "."]);
    run(root, "git", &["commit", "-m", "base"]);
}

fn run(cwd: &Path, program: &str, args: &[&str]) {
    let status = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .status()
        .unwrap_or_else(|err| panic!("failed to execute {program}: {err}"));
    assert!(
        status.success(),
        "{program} {:?} failed with status {status}",
        args
    );
}

fn assert_saved_state_contract(
    saved_state_info: &Option<Value>,
    clock: &Clock,
    mergebase_with: &str,
) {
    match saved_state_info {
        Some(Value::Object(map)) => {
            assert_eq!(
                map.get("error"),
                Some(&Value::Utf8String(
                    "No suitable saved state found".to_string()
                ))
            );
        }
        other => panic!("expected saved-state-info object, got {other:?}"),
    }

    match clock {
        Clock::ScmAware(clock) => {
            assert_eq!(
                clock
                    .scm
                    .as_ref()
                    .and_then(|scm| scm.mergebase_with.as_deref()),
                Some(mergebase_with)
            );
        }
        other => panic!("expected saved-state clock, got {other:?}"),
    }
}

fn assert_trigger_output_contains(path: &Path, needle: &str) {
    for _ in 0..500 {
        if let Ok(contents) = fs::read_to_string(path) {
            if contents.contains(needle) {
                return;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("trigger output {} did not contain {needle}", path.display());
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
