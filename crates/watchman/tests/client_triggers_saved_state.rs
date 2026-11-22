/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(test)]
#![cfg(unix)]

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use watchman::Value;
use watchman::fields::NameOnly;
use watchman::pdu::{
    Clock, ClockSpec, FatClockData, QueryRequestCommon, SavedStateClockData, ScmAwareClockData,
    SubscribeRequest, TriggerRequest, TriggerStdinConfig,
};
use watchman::protocol::ProtocolState;
use watchman::watcher::{FileChange, FileChangeKind, WatcherOutcome};
use watchman::{CanonicalPath, Connector};

mod common;

#[tokio::test]
async fn trigger_register_list_and_remove() {
    let dir = common::temp_dir();
    let root = common::subdir(&dir, "root");
    fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    let sock = dir.path().join("sock");
    let server = common::spawn_state_server(&sock, ProtocolState::default());
    let (client, resolved) = common::connect_and_resolve(&sock, &root).await;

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
    server.finished().await;
}

#[tokio::test]
async fn restart_preserves_trigger_registration_and_execution() {
    let dir = common::temp_dir();
    let root = common::subdir(&dir, "root");
    fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    let output = root.join("trigger-restart-output.txt");
    let script = common::write_trigger_script(&root, &output);
    let statefile = dir.path().join("state").join("state.json");

    let sock = dir.path().join("sock");
    let server = common::spawn_state_server(
        &sock,
        ProtocolState::with_statefile(Some(statefile.clone())),
    );
    let (client, resolved) = common::connect_and_resolve(&sock, &root).await;
    client
        .register_trigger(
            &resolved,
            TriggerRequest {
                name: "record-restarted".to_string(),
                command: vec!["/bin/sh".to_string(), script.to_string_lossy().to_string()],
                append_files: true,
                stdin: Some(TriggerStdinConfig::NamePerLine),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    drop(client);
    server.finished().await;

    let (restored, warnings) = ProtocolState::restore_from_statefile(Some(statefile)).unwrap();
    assert!(
        warnings.is_empty(),
        "unexpected restore warnings: {warnings:?}"
    );

    let restored = Arc::new(Mutex::new(restored));
    let sock = dir.path().join("sock-restored");
    let server = common::spawn_shared_state_server(&sock, Arc::clone(&restored));
    let client = Connector::new()
        .unix_domain_socket(&sock)
        .connect()
        .await
        .unwrap();
    let watch_list = client.watch_list().await.unwrap();
    assert_eq!(watch_list.roots, vec![root.clone()]);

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
    wait_for_trigger_output(&restored, &output, "src/restarted.rs");

    drop(client);
    server.finished().await;
}

#[tokio::test]
async fn saved_state_query_and_subscribe_survive_restart() {
    let dir = common::temp_dir();
    let root = common::subdir(&dir, "root");
    fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    common::init_git_repo(&root);
    let statefile = dir.path().join("state").join("state.json");
    let local_storage = common::subdir(&dir, "cache");
    fs::create_dir_all(local_storage.join("demo")).unwrap();

    let sock = dir.path().join("sock");
    let server = common::spawn_state_server(
        &sock,
        ProtocolState::with_statefile(Some(statefile.clone())),
    );
    let (client, _resolved) = common::connect_and_resolve(&sock, &root).await;
    drop(client);
    server.finished().await;

    let (restored, warnings) = ProtocolState::restore_from_statefile(Some(statefile)).unwrap();
    assert!(
        warnings.is_empty(),
        "unexpected restore warnings: {warnings:?}"
    );

    let sock = dir.path().join("sock-restored");
    let server = common::spawn_state_server(&sock, restored);
    let (client, resolved) = common::connect_and_resolve(&sock, &root).await;

    let result = client
        .query::<NameOnly>(
            &resolved,
            QueryRequestCommon {
                since: Some(saved_state_since_request("main", &local_storage)),
                fields: vec!["name"],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_saved_state_miss(result.saved_state_info.as_ref(), &result.clock, "main");

    let (mut sub, setup) = client
        .subscribe::<NameOnly>(
            &resolved,
            SubscribeRequest {
                since: Some(saved_state_since_request("main", &local_storage)),
                fields: vec!["name"],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_saved_state_miss(setup.saved_state_info.as_ref(), &setup.clock, "main");

    match sub.next().await.unwrap() {
        watchman::SubscriptionData::FilesChanged(result) => {
            assert_saved_state_miss(result.saved_state_info.as_ref(), &result.clock, "main");
        }
        other => panic!("expected FilesChanged unilateral, got {other:?}"),
    }

    sub.cancel().await.unwrap();
    drop(client);
    server.finished().await;
}

fn saved_state_since_request(mergebase_with: &str, local_storage_path: &Path) -> Clock {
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
                        Value::Utf8String(local_storage_path.display().to_string()),
                    ),
                ]))),
            }),
        }),
    })
}

fn assert_saved_state_miss(saved_state_info: Option<&Value>, clock: &Clock, mergebase_with: &str) {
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
        other @ Clock::Spec(_) => panic!("expected saved-state clock, got {other:?}"),
    }
}

/// Polls the daemon's runtime activity (which launches due triggers) until the
/// trigger has written `needle`, failing on any runtime error.
fn wait_for_trigger_output(state: &Arc<Mutex<ProtocolState>>, path: &Path, needle: &str) {
    common::wait_until_for(
        &format!("trigger output {} to contain {needle}", path.display()),
        Duration::from_secs(5),
        || {
            let errors = state.lock().unwrap().poll_runtime_activity();
            assert!(errors.is_empty(), "trigger runtime errors: {errors:?}");
            fs::read_to_string(path).is_ok_and(|contents| contents.contains(needle))
        },
    );
}
