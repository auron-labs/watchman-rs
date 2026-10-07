/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use serde::Deserialize;
#[cfg(unix)]
use serde_json::Value;
use serde_json::json;
#[cfg(unix)]
use sha1::{Digest, Sha1};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use watchman::file_metadata::PlatformMetadataExt;
#[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
use watchman::fs_detect::detect_case_sensitivity;
use watchman::prelude::*;
use watchman::protocol::ProtocolState;
use watchman::session::ClientSession;
use watchman::watcher::{FileChange, FileChangeKind, WatcherOutcome};

#[cfg(unix)]
use std::ffi::OsStr;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(unix)]
use std::os::unix::fs::symlink;

pub mod byte_paths;

/// A positive clock sync timeout must leave the platform watcher enough time
/// to observe the cookie. FSEvents scheduling is not bounded by the minimum
/// sync interval, so tests that require a genuine sync use this budget; a
/// tighter bound makes the assertion depend on watcher latency.
const CLOCK_SYNC_TIMEOUT_MS: u64 = 2_000;

/// Names of the file entries in a `files` result array, with directory
/// entries dropped. On Windows NTFS a content write to a child file bumps the
/// parent directory's mtime, so a `since` result can contain directory
/// entries a Unix run would never produce; the tests only assert the files.
fn file_names(files: &serde_json::Value, root: &std::path::Path) -> Vec<String> {
    files
        .as_array()
        .expect("files must be an array")
        .iter()
        .filter_map(|value| value.as_str().map(str::to_owned))
        .filter(|name| !root.join(name).is_dir())
        .collect()
}

query_result_type! {
    struct TimestampQueryResultFields {
        name: NameField,
        atime_ms: ATimeInMillisecondsField,
        mtime_us: MTimeInMicrosecondsField,
        ctime_ns: CTimeInNanosecondsField,
    }
}

#[test]
fn query_without_since_returns_initial_file_index() {
    let root = temp_root("query-since");
    std::fs::write(root.join("tracked.txt"), b"tracked").unwrap();
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let response = state.handle_request(
        &[json!("query"), json!(root), json!({"fields": ["name"]})],
        "/tmp/sock",
    );

    assert_eq!(response[0]["is_fresh_instance"], true);
    assert_eq!(response[0]["files"], json!(["tracked.txt"]));
    assert!(response[0]["clock"].as_str().unwrap().starts_with("c:"));
}

#[test]
fn clock_validates_sync_timeout_argument_shape() {
    let root = temp_root("clock-sync-timeout");
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let bad = state.handle_request(
        &[
            json!("clock"),
            json!(root.clone()),
            json!({"sync_timeout": "bad"}),
        ],
        "/tmp/sock",
    );
    assert!(bad[0]["error"].as_str().unwrap().contains("sync_timeout"));

    let ok = state.handle_request(
        &[
            json!("clock"),
            json!(root.clone()),
            json!({"sync_timeout": CLOCK_SYNC_TIMEOUT_MS}),
        ],
        "/tmp/sock",
    );
    let next = state.handle_request(
        &[
            json!("clock"),
            json!(root),
            json!({"sync_timeout": CLOCK_SYNC_TIMEOUT_MS}),
        ],
        "/tmp/sock",
    );
    assert_ne!(ok[0]["clock"], next[0]["clock"]);
}

#[test]
fn clock_sync_timeout_semantics_match_cpp_contract() {
    let root = temp_root("clock-sync-semantics");
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let first_unsynced = state.handle_request(&[json!("clock"), json!(root.clone())], "/tmp/sock")
        [0]["clock"]
        .as_str()
        .unwrap()
        .to_string();
    let second_unsynced = state.handle_request(&[json!("clock"), json!(root.clone())], "/tmp/sock")
        [0]["clock"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(first_unsynced, second_unsynced);

    let disabled_sync = state.handle_request(
        &[
            json!("clock"),
            json!(root.clone()),
            json!({"sync_timeout": 0}),
        ],
        "/tmp/sock",
    )[0]["clock"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(second_unsynced, disabled_sync);

    let synced = state.handle_request(
        &[
            json!("clock"),
            json!(root.clone()),
            json!({"sync_timeout": CLOCK_SYNC_TIMEOUT_MS}),
        ],
        "/tmp/sock",
    )[0]["clock"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(disabled_sync, synced);
}

#[test]
fn query_response_omits_internal_cookie_debug_payload() {
    let root = temp_root("query-sync-semantics");
    std::fs::write(root.join("tracked.txt"), b"tracked").unwrap();

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let default_sync = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"]}),
        ],
        "/tmp/sock",
    );
    assert!(default_sync[0].get("debug").is_none());

    let sync_disabled = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({"fields": ["name"], "sync_timeout": 0}),
        ],
        "/tmp/sock",
    );
    assert!(sync_disabled[0].get("debug").is_none());
}

#[test]
fn malformed_query_returns_structured_error() {
    let root = temp_root("query-malformed");
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let response = state.handle_request(
        &[json!("query"), json!(root), json!({"fields": "name"})],
        "/tmp/sock",
    );

    let error = response[0]["error"].as_str().unwrap();
    assert!(error.contains("failed to parse query"));
    assert!(error.contains("fields"));
}

#[test]
fn query_rejects_unknown_field_name_with_parse_error() {
    let root = temp_root("query-unknown-field");
    std::fs::write(root.join("tracked.txt"), b"tracked").unwrap();
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let response = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({"fields": ["name", "unknown_field"]}),
        ],
        "/tmp/sock",
    );

    let error = response[0]["error"].as_str().unwrap();
    assert!(error.contains("failed to parse query: unknown field name"));
}

#[test]
fn query_supports_atime_fields_and_exists_term() {
    let root = temp_root("query-atime-fields");
    std::fs::write(root.join("tracked.txt"), b"tracked").unwrap();
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let response = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({
                "fields": ["name", "atime", "atime_ms", "atime_us", "atime_ns", "atime_f"],
                "expression": "exists"
            }),
        ],
        "/tmp/sock",
    );

    let files = response[0]["files"].as_array().unwrap();
    assert_eq!(files.len(), 1);
    let file = files[0].as_object().unwrap();
    assert_eq!(file["name"], json!("tracked.txt"));
    for key in ["atime", "atime_ms", "atime_us", "atime_ns"] {
        assert!(
            file[key].is_i64() || file[key].is_u64(),
            "expected {key} to be integer-like, got {}",
            file[key]
        );
    }
    assert!(
        file["atime_f"].is_f64(),
        "expected atime_f to be floating point"
    );
}

#[test]
fn query_result_type_field_list_exposes_public_timestamp_names() {
    query_result_type! {
        struct QueryExampleFields {
            name: NameField,
            atime: ATimeField,
            atime_ms: ATimeInMillisecondsField,
            atime_us: ATimeInMicrosecondsField,
            atime_ns: ATimeInNanosecondsField,
            ctime_ms: CTimeInMillisecondsField,
            mtime_ns: MTimeInNanosecondsField,
        }
    }

    assert_eq!(
        QueryExampleFields::field_list(),
        vec![
            "name", "atime", "atime_ms", "atime_us", "atime_ns", "ctime_ms", "mtime_ns",
        ]
    );
}

#[test]
fn query_result_type_deserializes_timestamp_suffix_fields() {
    let root = temp_root("query-result-type-timestamps");
    std::fs::write(root.join("tracked.txt"), b"tracked").unwrap();
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let response = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({"fields": TimestampQueryResultFields::field_list()}),
        ],
        "/tmp/sock",
    );

    let envelope = response.into_iter().next().unwrap();
    let raw_file = envelope["files"].as_array().unwrap()[0].clone();
    let result: QueryResult<TimestampQueryResultFields> = serde_json::from_value(envelope).unwrap();
    let file = result.files.unwrap().into_iter().next().unwrap();

    assert_eq!(file.name.to_string_lossy(), "tracked.txt");
    assert_eq!(*file.atime_ms, raw_file["atime_ms"].as_i64().unwrap());
    assert_eq!(*file.mtime_us, raw_file["mtime_us"].as_i64().unwrap());
    assert_eq!(*file.ctime_ns, raw_file["ctime_ns"].as_i64().unwrap());
}

#[test]
fn query_wildmatch_multislash_only_applies_to_match_term() {
    let root = temp_root("query-wildmatch-multislash");
    std::fs::create_dir_all(root.join("foo/bar")).unwrap();
    std::fs::write(root.join("foo/bar/baz.txt"), b"tracked").unwrap();
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let match_response = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({
                "fields": ["name"],
                "expression": ["match", "foo////bar//baz.txt", "wholename"]
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(match_response[0]["files"], json!(["foo/bar/baz.txt"]));

    let glob_response = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({
                "fields": ["name"],
                "glob": ["foo////bar//baz.txt"]
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(glob_response[0]["files"], json!([]));
}

#[test]
#[cfg(unix)]
fn query_size_field_reports_symlink_length() {
    let root = temp_root("query-symlink-size");
    std::fs::write(root.join("target.txt"), b"tracked").unwrap();
    symlink("target.txt", root.join("link.txt")).unwrap();

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let response = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({
                "fields": ["name", "size", "type"],
                "path": [{"path": "link.txt", "depth": 0}],
            }),
        ],
        "/tmp/sock",
    );

    let file = response[0]["files"][0].as_object().unwrap();
    assert_eq!(file["name"], json!("link.txt"));
    assert_eq!(file["type"], json!("l"));
    assert_eq!(file["size"], json!(10));
}

#[test]
fn query_since_tick_returns_changed_files_and_requested_metadata() {
    let root = temp_root("query-delta");
    std::fs::write(root.join("before.txt"), b"before").unwrap();
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let clock = state.handle_request(
        &[
            json!("clock"),
            json!(root.clone()),
            json!({"sync_timeout": 0}),
        ],
        "/tmp/sock",
    )[0]["clock"]
        .as_str()
        .unwrap()
        .to_string();

    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: root.join("after.txt"),
            kind: FileChangeKind::Create,
        }]),
    ));

    let response = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({
                "fields": ["name", "exists", "cclock", "oclock"],
                "since": clock,
                "sync_timeout": 0
            }),
        ],
        "/tmp/sock",
    );

    assert_eq!(response[0]["is_fresh_instance"], false);
    let files = response[0]["files"].as_array().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["name"], json!("after.txt"));
    assert_eq!(files[0]["exists"], json!(true));
    assert!(files[0]["cclock"].as_str().unwrap().starts_with("c:"));
    assert!(files[0]["oclock"].as_str().unwrap().starts_with("c:"));
}

#[test]
fn query_deleted_files_retain_metadata_for_downstream_consumers() {
    let root = temp_root("query-deleted-metadata");
    std::fs::write(root.join("one.test.js"), b"initial").unwrap();
    std::fs::write(root.join("cold.test.js"), b"initial crawl only").unwrap();
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    // Cover both initial crawl metadata and metadata refreshed by notifications.
    std::fs::write(root.join("one.test.js"), b"modified contents").unwrap();
    std::fs::write(root.join("two.test.js"), b"created").unwrap();
    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![
            FileChange {
                path: root.join("one.test.js"),
                kind: FileChangeKind::Modify
            },
            FileChange {
                path: root.join("two.test.js"),
                kind: FileChangeKind::Create
            },
        ]),
    ));
    let fields = json!([
        "name", "exists", "type", "mode", "mtime", "mtime_ms", "size"
    ]);
    let before = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": fields, "sync_timeout": 0}),
        ],
        "/tmp/sock",
    );
    std::fs::rename(root.join("one.test.js"), root.join("renamed.test.js")).unwrap();
    std::fs::remove_file(root.join("two.test.js")).unwrap();
    std::fs::remove_file(root.join("cold.test.js")).unwrap();
    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![
            FileChange {
                path: root.join("one.test.js"),
                kind: FileChangeKind::Delete
            },
            FileChange {
                path: root.join("renamed.test.js"),
                kind: FileChangeKind::Create
            },
            FileChange {
                path: root.join("two.test.js"),
                kind: FileChangeKind::Delete
            },
            FileChange {
                path: root.join("cold.test.js"),
                kind: FileChangeKind::Delete
            },
        ]),
    ));
    for expression in [
        json!("true"),
        json!(["allof", ["type", "f"], ["suffix", ["js"]]]),
    ] {
        let after = state.handle_request(
            &[
                json!("query"),
                json!(root.clone()),
                json!({
                    "fields": fields, "since": before[0]["clock"],
                    "expression": expression, "sync_timeout": 0,
                }),
            ],
            "/tmp/sock",
        );
        assert_eq!(after[0]["is_fresh_instance"], false);
        let files = after[0]["files"].as_array().unwrap();
        assert_eq!(files.len(), 4, "{after:?}");
        for original in before[0]["files"].as_array().unwrap() {
            let mut expected = original.clone();
            expected["exists"] = json!(false);
            assert!(
                files.contains(&expected),
                "missing deletion {expected}: {files:?}"
            );
        }
    }
}

#[test]
fn query_since_timestamp_is_inclusive_and_not_fresh() {
    let root = temp_root("query-since-timestamp");
    std::fs::write(root.join("tracked.txt"), b"before").unwrap();
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;

    std::fs::write(root.join("tracked.txt"), b"after").unwrap();
    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: root.join("tracked.txt"),
            kind: FileChangeKind::Modify,
        }]),
    ));

    let response = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({
                "fields": ["name", "new"],
                "since": timestamp,
            }),
        ],
        "/tmp/sock",
    );

    assert_eq!(response[0]["is_fresh_instance"], json!(false));
    assert_eq!(
        response[0]["files"],
        json!([{"name": "tracked.txt", "new": false}])
    );
}

#[test]
fn query_since_after_debug_recrawl_surfaces_warning_unless_suppressed() {
    let root = temp_root("query-recrawl-warning");
    std::fs::write(root.join("111"), b"one\n").unwrap();

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let initial = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"]}),
        ],
        "/tmp/sock",
    );
    let clock = initial[0]["clock"].as_str().unwrap().to_string();

    std::fs::remove_file(root.join("111")).unwrap();
    let _ = state.handle_request(&[json!("debug-recrawl"), json!(root.clone())], "/tmp/sock");
    std::fs::write(root.join("222"), b"two\n").unwrap();
    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![
            FileChange {
                path: root.join("111"),
                kind: FileChangeKind::Delete,
            },
            FileChange {
                path: root.join("222"),
                kind: FileChangeKind::Create,
            },
        ]),
    ));

    let mut response = Vec::new();
    wait_until(40, || {
        response = state.handle_request(
            &[
                json!("query"),
                json!(root.clone()),
                json!({"since": clock, "fields": ["name"]}),
            ],
            "/tmp/sock",
        );
        response[0]["is_fresh_instance"] == json!(true)
            && response[0]["files"] == json!(["222"])
            && response[0]["warning"]
                .as_str()
                .unwrap_or_default()
                .contains("Recrawled this watch")
    });
    assert_eq!(response[0]["is_fresh_instance"], json!(true));
    assert_eq!(response[0]["files"], json!(["222"]));
    assert!(
        response[0]["warning"]
            .as_str()
            .unwrap_or_default()
            .contains("Recrawled this watch")
    );

    let suppressed = temp_root("query-recrawl-warning-suppressed");
    std::fs::write(
        suppressed.join(".watchmanconfig"),
        br#"{"suppress_recrawl_warnings": true}"#,
    )
    .unwrap();
    std::fs::write(suppressed.join("111"), b"one\n").unwrap();

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(suppressed.clone())], "/tmp/sock");
    let initial = state.handle_request(
        &[
            json!("query"),
            json!(suppressed.clone()),
            json!({"fields": ["name"]}),
        ],
        "/tmp/sock",
    );
    let clock = initial[0]["clock"].as_str().unwrap().to_string();

    std::fs::remove_file(suppressed.join("111")).unwrap();
    let _ = state.handle_request(
        &[json!("debug-recrawl"), json!(suppressed.clone())],
        "/tmp/sock",
    );
    std::fs::write(suppressed.join("222"), b"two\n").unwrap();
    assert!(state.apply_watcher_outcome_for_test(
        &suppressed,
        WatcherOutcome::ApplyEvents(vec![
            FileChange {
                path: suppressed.join("111"),
                kind: FileChangeKind::Delete,
            },
            FileChange {
                path: suppressed.join("222"),
                kind: FileChangeKind::Create,
            },
        ]),
    ));

    let mut response = Vec::new();
    wait_until(40, || {
        response = state.handle_request(
            &[
                json!("query"),
                json!(suppressed.clone()),
                json!({"since": clock, "fields": ["name"]}),
            ],
            "/tmp/sock",
        );
        response[0]["is_fresh_instance"] == json!(true)
            && response[0]["files"] == json!([".watchmanconfig", "222"])
            && response[0].get("warning").is_none()
    });
    assert_eq!(response[0]["is_fresh_instance"], json!(true));
    assert_eq!(response[0]["files"], json!([".watchmanconfig", "222"]));
    assert!(response[0].get("warning").is_none());
}

#[test]
fn stale_clocks_rebuild_an_empty_fresh_tree_after_recrawl() {
    let root = temp_root("query-recrawl-empty");
    std::fs::write(root.join("tracked.txt"), b"tracked").unwrap();
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let initial = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"]}),
        ],
        "/tmp/sock",
    );
    let clock = initial[0]["clock"].as_str().unwrap().to_string();
    let prefix = clock.rsplit_once(':').unwrap().0;

    std::fs::remove_file(root.join("tracked.txt")).unwrap();
    let _ = state.handle_request(&[json!("debug-recrawl"), json!(root.clone())], "/tmp/sock");

    for saved_tick in [0, 1, 99] {
        let response = state.handle_request(
            &[
                json!("query"),
                json!(root.clone()),
                json!({
                    "fields": ["name"],
                    "since": format!("{prefix}:{saved_tick}"),
                    "empty_on_fresh_instance": true,
                }),
            ],
            "/tmp/sock",
        );
        assert_eq!(response[0]["is_fresh_instance"], json!(true));
        assert_eq!(response[0]["files"], json!([]));
    }
}

#[test]
fn query_since_named_cursor_persists_and_advances() {
    let root = temp_root("query-named-cursor");
    std::fs::write(root.join("before.txt"), b"before").unwrap();
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let first = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name", "new"], "since": "n:test"}),
        ],
        "/tmp/sock",
    );
    assert_eq!(first[0]["is_fresh_instance"], true);
    assert_eq!(
        first[0]["files"],
        json!([{"name": "before.txt", "new": true}])
    );

    let cursors = state.handle_request(
        &[json!("debug-show-cursors"), json!(root.clone())],
        "/tmp/sock",
    );
    let initial_tick = cursors[0]["cursors"]["n:test"]
        .as_u64()
        .expect("named cursor should store an initial tick");

    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: root.join("after.txt"),
            kind: FileChangeKind::Create,
        }]),
    ));

    let second = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name", "new"], "since": "n:test"}),
        ],
        "/tmp/sock",
    );
    assert_eq!(second[0]["is_fresh_instance"], false);
    assert_eq!(
        second[0]["files"],
        json!([{"name": "after.txt", "new": true}])
    );

    let cursors = state.handle_request(
        &[json!("debug-show-cursors"), json!(root.clone())],
        "/tmp/sock",
    );
    let advanced_tick = cursors[0]["cursors"]["n:test"].as_u64().unwrap();
    assert!(advanced_tick >= initial_tick);

    let third = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({"fields": ["name"], "since": "n:test"}),
        ],
        "/tmp/sock",
    );
    assert_eq!(third[0]["is_fresh_instance"], false);
    assert_eq!(third[0]["files"], json!([]));
}

#[test]
fn named_cursors_are_shared_across_client_sessions() {
    let root = temp_root("query-shared-named-cursor");
    std::fs::write(root.join("before.txt"), b"before").unwrap();
    let mut state = ProtocolState::default();
    let mut first_session = ClientSession::default();
    let mut second_session = ClientSession::default();
    for session in [&mut first_session, &mut second_session] {
        let _ = state
            .handle_request_for_session(
                session,
                &[json!("watch"), json!(root.clone())],
                "/tmp/sock",
            )
            .envelopes();
    }

    let first = state
        .handle_request_for_session(
            &mut first_session,
            &[
                json!("query"),
                json!(root.clone()),
                json!({"fields": ["name"], "since": "n:shared"}),
            ],
            "/tmp/sock",
        )
        .envelopes();
    assert_eq!(first[0]["is_fresh_instance"], json!(true));

    std::fs::write(root.join("after.txt"), b"after").unwrap();
    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: root.join("after.txt"),
            kind: FileChangeKind::Create,
        }]),
    ));

    let second = state
        .handle_request_for_session(
            &mut second_session,
            &[
                json!("query"),
                json!(root.clone()),
                json!({"fields": ["name"], "since": "n:shared"}),
            ],
            "/tmp/sock",
        )
        .envelopes();
    assert_eq!(second[0]["is_fresh_instance"], json!(false));
    assert_eq!(second[0]["files"], json!(["after.txt"]));

    let third = state
        .handle_request_for_session(
            &mut first_session,
            &[
                json!("query"),
                json!(root),
                json!({"fields": ["name"], "since": "n:shared"}),
            ],
            "/tmp/sock",
        )
        .envelopes();
    assert_eq!(third[0]["is_fresh_instance"], json!(false));
    assert_eq!(third[0]["files"], json!([]));
}

#[test]
fn watch_removal_and_readd_makes_previous_clock_fresh() {
    let root = temp_root("query-watch-readd");
    std::fs::write(root.join("before.txt"), b"before").unwrap();
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let initial = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"]}),
        ],
        "/tmp/sock",
    );
    let old_clock = initial[0]["clock"].as_str().unwrap().to_string();

    let deleted = state.handle_request(&[json!("watch-del"), json!(root.clone())], "/tmp/sock");
    assert_eq!(deleted[0]["watch-del"], json!(true));
    std::fs::remove_file(root.join("before.txt")).unwrap();
    std::fs::write(root.join("after.txt"), b"after").unwrap();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let recovered = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({"fields": ["name"], "since": old_clock}),
        ],
        "/tmp/sock",
    );
    assert_eq!(recovered[0]["is_fresh_instance"], json!(true));
    assert_eq!(recovered[0]["files"], json!(["after.txt"]));
}

#[test]
fn age_out_prunes_stale_named_cursors_and_preserves_suffix_queries() {
    let root = temp_root("query-age-file");
    std::fs::create_dir_all(root.join("a")).unwrap();
    std::fs::write(root.join("a/file.txt"), b"tracked").unwrap();
    std::fs::write(root.join("b.txt"), b"tracked").unwrap();

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let initial = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name", "exists"]}),
        ],
        "/tmp/sock",
    );
    assert_eq!(initial[0]["is_fresh_instance"], json!(true));
    let clock = initial[0]["clock"].as_str().unwrap().to_string();

    let initial_suffix = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"expression": ["suffix", "txt"], "fields": ["name"]}),
        ],
        "/tmp/sock",
    );
    assert_eq!(initial_suffix[0]["files"], json!(["a/file.txt", "b.txt"]));

    std::fs::remove_file(root.join("a/file.txt")).unwrap();
    std::fs::remove_dir(root.join("a")).unwrap();
    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![
            FileChange {
                path: root.join("a/file.txt"),
                kind: FileChangeKind::Delete,
            },
            FileChange {
                path: root.join("a"),
                kind: FileChangeKind::Delete,
            },
        ]),
    ));

    let before_prune = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name", "exists"], "since": clock.clone()}),
        ],
        "/tmp/sock",
    );
    assert_eq!(before_prune[0]["is_fresh_instance"], json!(false));

    let ageout = state.handle_request(
        &[json!("debug-ageout"), json!(root.clone()), json!(0)],
        "/tmp/sock",
    );
    assert_eq!(ageout[0]["ageout"], json!(true));

    let mut after_prune = Vec::new();
    wait_until(40, || {
        after_prune = state.handle_request(
            &[
                json!("query"),
                json!(root.clone()),
                json!({"fields": ["name", "exists"], "since": clock}),
            ],
            "/tmp/sock",
        );
        after_prune[0]["is_fresh_instance"] == json!(true)
            && after_prune[0]["files"] == json!([{"name": "b.txt", "exists": true}])
    });
    assert_eq!(after_prune[0]["is_fresh_instance"], json!(true));
    assert_eq!(
        after_prune[0]["files"],
        json!([{"name": "b.txt", "exists": true}])
    );

    std::fs::write(root.join("c.txt"), b"tracked").unwrap();
    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: root.join("c.txt"),
            kind: FileChangeKind::Create,
        }]),
    ));

    let suffix_after_prune = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({"expression": ["suffix", "txt"], "fields": ["name"]}),
        ],
        "/tmp/sock",
    );
    assert_eq!(suffix_after_prune[0]["files"], json!(["b.txt", "c.txt"]));
}

#[test]
fn stale_generation_since_returns_full_snapshot() {
    let root = temp_root("query-stale-generation");
    std::fs::write(root.join("tracked.txt"), b"tracked").unwrap();
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let response = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({"fields": ["name"], "since": "c:999:999:999:0"}),
        ],
        "/tmp/sock",
    );

    assert_eq!(response[0]["is_fresh_instance"], true);
    assert_eq!(response[0]["files"], json!(["tracked.txt"]));
}

#[test]
fn watch_project_requires_returned_watch_root_for_follow_up_query() {
    let root = temp_root("query-watch-project");
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    std::fs::create_dir_all(root.join("nested")).unwrap();
    std::fs::write(root.join("root.txt"), b"root").unwrap();
    std::fs::write(root.join("nested/child.txt"), b"child").unwrap();

    let mut state = ProtocolState::default();
    let watched = state.handle_request(
        &[json!("watch-project"), json!(root.join("nested"))],
        "/tmp/sock",
    );
    assert_eq!(watched[0]["watch"], json!(root.clone()));
    assert_eq!(watched[0]["relative_path"], json!("nested"));

    let nested_query = state.handle_request(
        &[
            json!("query"),
            json!(root.join("nested")),
            json!({"fields": ["name"]}),
        ],
        "/tmp/sock",
    );
    assert!(
        nested_query[0]["error"]
            .as_str()
            .unwrap()
            .contains("watchman::RootResolveError: failed to resolve root: unable to resolve root")
    );

    let response = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({"fields": ["name"], "relative_root": "nested"}),
        ],
        "/tmp/sock",
    );

    assert_eq!(response[0]["files"], json!(["child.txt"]));
}

#[test]
fn query_supports_generators_and_expression_filters() {
    let root = temp_root("query-generators");
    std::fs::write(root.join("tracked.txt"), b"tracked").unwrap();
    std::fs::create_dir_all(root.join("nested")).unwrap();
    std::fs::write(root.join("nested/child.rs"), b"child").unwrap();
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let globbed = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"], "glob": ["**/*.rs"]}),
        ],
        "/tmp/sock",
    );
    assert_eq!(globbed[0]["files"], json!(["nested/child.rs"]));

    let suffixed = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"], "suffix": ["txt"]}),
        ],
        "/tmp/sock",
    );
    assert_eq!(suffixed[0]["files"], json!(["tracked.txt"]));

    let named = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({"fields": ["name"], "expression": ["name", "tracked.txt"]}),
        ],
        "/tmp/sock",
    );
    assert_eq!(named[0]["files"], json!(["tracked.txt"]));
}

#[test]
fn query_default_case_sensitivity_follows_watched_root() {
    let root = temp_root("query-case-sensitive-root");
    std::fs::write(root.join("Hello"), b"hello").unwrap();
    std::fs::write(root.join("hello.c"), b"hello.c").unwrap();

    let expected_case_sensitive = expected_root_case_sensitivity(&root);

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let default_match = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"], "glob": ["Hello*"]}),
        ],
        "/tmp/sock",
    );
    let explicit_case_sensitive = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"], "glob": ["Hello*"], "case_sensitive": true}),
        ],
        "/tmp/sock",
    );
    let explicit_case_insensitive = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({"fields": ["name"], "glob": ["Hello*"], "case_sensitive": false}),
        ],
        "/tmp/sock",
    );

    let expected_default = if expected_case_sensitive {
        json!(["Hello"])
    } else {
        json!(["Hello", "hello.c"])
    };

    assert_eq!(default_match[0]["files"], expected_default);
    assert_eq!(explicit_case_sensitive[0]["files"], json!(["Hello"]));
    assert_eq!(
        explicit_case_insensitive[0]["files"],
        json!(["Hello", "hello.c"])
    );
}

#[test]
fn query_generator_parity_validation_and_dedup_behaviors() {
    let root = temp_root("query-phase6-generator-parity");
    std::fs::create_dir_all(root.join("includes/second")).unwrap();
    std::fs::write(root.join("foo.C"), b"c").unwrap();
    std::fs::write(root.join("includes/a.h"), b"a").unwrap();
    std::fs::write(root.join("includes/second/bar.h"), b"bar").unwrap();

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let suffix_string = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"], "suffix": "c"}),
        ],
        "/tmp/sock",
    );
    assert_eq!(suffix_string[0]["files"], json!(["foo.C"]));

    let suffix_glob_conflict = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"], "suffix": ["c"], "glob": ["**/*.h"]}),
        ],
        "/tmp/sock",
    );
    assert!(
        suffix_glob_conflict[0]["error"]
            .as_str()
            .unwrap()
            .contains("'suffix' cannot be used together with the 'glob' generator")
    );

    let path_depth_unlimited = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({
                "fields": ["name"],
                "path": [{"path": "includes/second/bar.h", "depth": -1}],
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(
        path_depth_unlimited[0]["files"],
        json!(["includes/second/bar.h"])
    );

    let dedup_overlap = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({
                "fields": ["name"],
                "glob": ["**/*.h", "**/**/*.h", "includes/*.h"],
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(
        dedup_overlap[0]["files"],
        json!(["includes/a.h", "includes/second/bar.h"])
    );

    let path_duplicates = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({
                "fields": ["name"],
                "path": ["includes", {"path": "includes/a.h", "depth": 0}],
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(
        path_duplicates[0]["files"],
        json!([
            "includes/a.h",
            "includes/second",
            "includes/second/bar.h",
            "includes/a.h"
        ])
    );

    let dedup_path_duplicates = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({
                "fields": ["name"],
                "path": ["includes", {"path": "includes/a.h", "depth": 0}],
                "dedup_results": true,
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(
        dedup_path_duplicates[0]["files"],
        json!(["includes/a.h", "includes/second", "includes/second/bar.h"])
    );

    let empty_glob = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"], "glob": []}),
        ],
        "/tmp/sock",
    );
    assert_eq!(empty_glob[0]["files"], json!([]));

    let empty_path = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"], "path": []}),
        ],
        "/tmp/sock",
    );
    assert_eq!(empty_path[0]["files"], json!([]));

    let empty_suffix = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"], "suffix": []}),
        ],
        "/tmp/sock",
    );
    assert_eq!(empty_suffix[0]["files"], json!([]));

    let absolute_glob = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"], "glob": ["//fbandroid/*.cpp"]}),
        ],
        "/tmp/sock",
    );
    assert!(
        absolute_glob[0]["error"]
            .as_str()
            .unwrap()
            .contains("is an absolute path")
    );

    let bad_glob_noescape = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({"fields": ["name"], "glob": ["**/*.h"], "glob_noescape": 1}),
        ],
        "/tmp/sock",
    );
    assert!(
        bad_glob_noescape[0]["error"]
            .as_str()
            .unwrap()
            .contains("glob_noescape must be a boolean")
    );
}

#[test]
fn query_generator_parity_respects_relative_root_case_and_glob_flags() {
    let root = temp_root("query-phase6-generator-options");
    std::fs::create_dir_all(root.join("includes/second")).unwrap();
    std::fs::create_dir_all(root.join("Hello")).unwrap();
    std::fs::write(root.join("includes/second/bar.h"), b"bar").unwrap();
    std::fs::write(root.join(".hidden.c"), b"hidden").unwrap();
    std::fs::write(root.join("HelloFile"), b"x").unwrap();
    std::fs::write(root.join("hello.c"), b"x").unwrap();
    #[cfg(unix)]
    {
        // Windows forbids a literal '*' in filenames, so the noescape fixture
        // and its assertions are unix-only.
        std::fs::write(root.join("escape*star.h"), b"x").unwrap();
    }

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let normalized_relative_root = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({
                "fields": ["name"],
                "glob": ["**/*.h"],
                "relative_root": "includes\\second",
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(normalized_relative_root[0]["files"], json!(["bar.h"]));

    let dotfiles_disabled = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"], "glob": ["*.c"]}),
        ],
        "/tmp/sock",
    );
    assert_eq!(dotfiles_disabled[0]["files"], json!(["hello.c"]));

    let dotfiles_enabled = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"], "glob": ["*.c"], "glob_includedotfiles": true}),
        ],
        "/tmp/sock",
    );
    assert_eq!(
        dotfiles_enabled[0]["files"],
        json!([".hidden.c", "hello.c"])
    );

    #[cfg(unix)]
    {
        let noescape_disabled = state.handle_request(
            &[
                json!("query"),
                json!(root.clone()),
                json!({"fields": ["name"], "glob": ["escape\\*star.h"], "glob_noescape": false}),
            ],
            "/tmp/sock",
        );
        assert_eq!(noescape_disabled[0]["files"], json!(["escape*star.h"]));

        let noescape_enabled = state.handle_request(
            &[
                json!("query"),
                json!(root.clone()),
                json!({"fields": ["name"], "glob": ["escape\\*star.h"], "glob_noescape": true}),
            ],
            "/tmp/sock",
        );
        assert_eq!(noescape_enabled[0]["files"], json!([]));
    }

    let case_sensitive_true = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"], "glob": ["Hello*"], "case_sensitive": true}),
        ],
        "/tmp/sock",
    );
    assert_eq!(
        case_sensitive_true[0]["files"],
        json!(["Hello", "HelloFile"])
    );

    let case_sensitive_false = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({"fields": ["name"], "glob": ["Hello*"], "case_sensitive": false}),
        ],
        "/tmp/sock",
    );
    assert_eq!(
        case_sensitive_false[0]["files"],
        json!(["Hello", "HelloFile", "hello.c"])
    );
}

#[test]
fn query_since_unions_with_path_generator_and_only_dedups_when_requested() {
    let root = temp_root("query-since-path-union");
    std::fs::create_dir_all(root.join("scoped")).unwrap();
    std::fs::write(root.join("scoped/keep.txt"), b"keep").unwrap();
    std::fs::write(root.join("scoped/overlap.txt"), b"before").unwrap();

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let clock = state.handle_request(
        &[
            json!("clock"),
            json!(root.clone()),
            json!({"sync_timeout": 0}),
        ],
        "/tmp/sock",
    )[0]["clock"]
        .as_str()
        .unwrap()
        .to_string();

    std::fs::write(root.join("changed-outside.txt"), b"changed").unwrap();
    std::fs::write(root.join("scoped/overlap.txt"), b"after").unwrap();
    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![
            FileChange {
                path: root.join("changed-outside.txt"),
                kind: FileChangeKind::Create,
            },
            FileChange {
                path: root.join("scoped/overlap.txt"),
                kind: FileChangeKind::Modify,
            },
        ]),
    ));

    let union = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({
                "fields": ["name"],
                "since": clock.clone(),
                "sync_timeout": 0,
                "path": [
                    {"path": "scoped/keep.txt", "depth": 0},
                    {"path": "scoped/overlap.txt", "depth": 0},
                ],
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(
        file_names(&union[0]["files"], &root),
        [
            "changed-outside.txt",
            "scoped/overlap.txt",
            "scoped/keep.txt",
            "scoped/overlap.txt"
        ]
    );

    let deduped = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({
                "fields": ["name"],
                "since": clock,
                "sync_timeout": 0,
                "path": [
                    {"path": "scoped/keep.txt", "depth": 0},
                    {"path": "scoped/overlap.txt", "depth": 0},
                ],
                "dedup_results": true,
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(
        file_names(&deduped[0]["files"], &root),
        [
            "changed-outside.txt",
            "scoped/overlap.txt",
            "scoped/keep.txt"
        ]
    );
}

#[test]
fn query_since_unions_with_glob_generator_and_dedups_overlap() {
    let root = temp_root("query-since-glob-union");
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/static.rs"), b"static").unwrap();
    std::fs::write(root.join("src/changed.rs"), b"before").unwrap();

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let clock = state.handle_request(
        &[
            json!("clock"),
            json!(root.clone()),
            json!({"sync_timeout": 0}),
        ],
        "/tmp/sock",
    )[0]["clock"]
        .as_str()
        .unwrap()
        .to_string();

    std::fs::write(root.join("src/changed.rs"), b"after").unwrap();
    std::fs::write(root.join("changed-outside.txt"), b"changed").unwrap();
    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![
            FileChange {
                path: root.join("src/changed.rs"),
                kind: FileChangeKind::Modify,
            },
            FileChange {
                path: root.join("changed-outside.txt"),
                kind: FileChangeKind::Create,
            },
        ]),
    ));

    let response = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({
                "fields": ["name"],
                "since": clock,
                "sync_timeout": 0,
                "glob": ["**/*.rs"],
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(
        file_names(&response[0]["files"], &root),
        ["changed-outside.txt", "src/changed.rs", "src/static.rs"]
    );
}

#[test]
fn query_glob_rejects_unresolved_relative_root() {
    let root = temp_root("query-bogus-relative-root");
    std::fs::create_dir_all(root.join("includes")).unwrap();
    std::fs::write(root.join("includes/a.h"), b"a").unwrap();

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let response = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({
                "fields": ["name"],
                "glob": ["*/*.h"],
                "relative_root": "bogus",
            }),
        ],
        "/tmp/sock",
    );
    assert!(
        response[0]["error"].as_str().unwrap().contains(
            "glob_generator could not resolve bogus, check your relative_root parameter!"
        )
    );
}

#[test]
fn query_rejects_non_string_since_without_saved_state_flow() {
    let root = temp_root("query-invalid-since");
    std::fs::write(root.join("tracked.txt"), b"tracked").unwrap();
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let response = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({"fields": ["name"], "since": false}),
        ],
        "/tmp/sock",
    );

    assert!(
        response[0]["error"]
            .as_str()
            .unwrap()
            .contains("failed to parse query: invalid value for 'since'")
    );
}

#[test]
fn query_request_id_must_be_a_string() {
    let root = temp_root("query-request-id-validation");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

    let mut state = ProtocolState::default();
    let watch = state.handle_request(&[json!("watch-project"), json!(root.clone())], "/tmp/sock");
    let watch_root = watch[0]["watch"].as_str().unwrap().to_string();

    let response = state.handle_request(
        &[
            json!("query"),
            json!(watch_root),
            json!({"fields": ["name"], "request_id": 7}),
        ],
        "/tmp/sock",
    );

    assert!(
        response[0]["error"]
            .as_str()
            .unwrap()
            .contains("'request_id' must be a string")
    );
}

#[test]
fn query_rejects_invalid_payloads_with_parse_errors() {
    let root = temp_root("query-invalid-payload");
    std::fs::write(root.join("tracked.txt"), b"tracked").unwrap();
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let invalid_expr = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"], "expression": ["allof", "dont-implement-this-term"]}),
        ],
        "/tmp/sock",
    );
    assert!(
        invalid_expr[0]["error"]
            .as_str()
            .unwrap()
            .contains("failed to parse query: unknown expression term 'dont-implement-this-term'")
    );

    let bare_name = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"], "expression": "name", "case_sensitive": true}),
        ],
        "/tmp/sock",
    );
    assert!(
        bare_name[0]["error"]
            .as_str()
            .unwrap()
            .contains("failed to parse query: Expected array for 'name' term")
    );

    let bad_name_arity = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"], "expression": ["name", "one", "two", "three"], "case_sensitive": true}),
        ],
        "/tmp/sock",
    );
    assert!(
        bad_name_arity[0]["error"]
            .as_str()
            .unwrap()
            .contains("failed to parse query: Invalid number of arguments for 'name' term")
    );

    let bad_name_argument = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"], "expression": ["name", 2], "case_sensitive": true}),
        ],
        "/tmp/sock",
    );
    assert!(bad_name_argument[0]["error"].as_str().unwrap().contains(
        "failed to parse query: Argument 2 to 'name' must be either a string or an array of string"
    ));

    let bad_name_scope = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"], "expression": ["name", "tracked.txt", "oops"], "case_sensitive": true}),
        ],
        "/tmp/sock",
    );
    assert!(
        bad_name_scope[0]["error"]
            .as_str()
            .unwrap()
            .contains("failed to parse query: Invalid scope 'oops' for name expression")
    );

    let bad_sync_timeout = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({"fields": ["name"], "sync_timeout": -1}),
        ],
        "/tmp/sock",
    );
    assert!(
        bad_sync_timeout[0]["error"]
            .as_str()
            .unwrap()
            .contains("failed to parse query: sync_timeout must be an integer value >= 0")
    );

    let bad_lock_timeout = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"], "lock_timeout": -1}),
        ],
        "/tmp/sock",
    );
    assert!(
        bad_lock_timeout[0]["error"]
            .as_str()
            .unwrap()
            .contains("failed to parse query: lock_timeout must be an integer value >= 0")
    );

    let bad_always_include_directories = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({"fields": ["name"], "always_include_directories": 1}),
        ],
        "/tmp/sock",
    );
    assert!(
        bad_always_include_directories[0]["error"]
            .as_str()
            .unwrap()
            .contains("failed to parse query: always_include_directories must be a boolean")
    );
}

#[test]
fn query_supports_match_pcre_dirname_and_casefolded_name_terms() {
    let root = temp_root("query-phase5-term-surface");
    std::fs::create_dir_all(root.join("src/inner")).unwrap();
    std::fs::create_dir_all(root.join("other")).unwrap();
    std::fs::write(root.join("src/main.rs"), b"main").unwrap();
    std::fs::write(root.join("src/inner/helper.TXT"), b"helper").unwrap();
    std::fs::write(root.join("other/readme.md"), b"readme").unwrap();

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let matched = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({
                "fields": ["name"],
                "expression": ["match", "*.rs", "basename", {"includedotfiles": true, "noescape": false}],
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(matched[0]["files"], json!(["src/main.rs"]));

    let pcre = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({
                "fields": ["name"],
                "expression": ["ipcre", "helper\\.txt$", "basename"],
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(pcre[0]["files"], json!(["src/inner/helper.TXT"]));

    let dirname = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({
                "fields": ["name"],
                "expression": ["dirname", "src", ["depth", "ge", 1]],
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(dirname[0]["files"], json!(["src/inner/helper.TXT"]));

    let iname = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"], "expression": ["iname", "helper.txt"]}),
        ],
        "/tmp/sock",
    );
    assert_eq!(iname[0]["files"], json!(["src/inner/helper.TXT"]));

    let imatch = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({
                "fields": ["name"],
                "expression": ["imatch", "*.txt", "basename"],
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(imatch[0]["files"], json!(["src/inner/helper.TXT"]));

    let idirname = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({
                "fields": ["name"],
                "expression": ["idirname", "SRC", ["depth", "ge", 1]],
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(idirname[0]["files"], json!(["src/inner/helper.TXT"]));

    let suffix_set = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({
                "fields": ["name"],
                "expression": ["suffix", ["rs", "txt"]],
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(
        suffix_set[0]["files"],
        json!(["src/inner/helper.TXT", "src/main.rs"])
    );

    let name_array = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({
                "fields": ["name"],
                "expression": ["name", ["src/main.rs", "other/readme.md"], "wholename"],
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(
        name_array[0]["files"],
        json!(["other/readme.md", "src/main.rs"])
    );
}

#[test]
fn query_name_expression_validates_scope_argument_type() {
    let root = temp_root("query-name-scope-type");
    std::fs::write(root.join("foo.c"), b"foo").unwrap();

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let invalid_scope_type = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({
                "fields": ["name"],
                "expression": ["name", "one", 2],
                "case_sensitive": true,
            }),
        ],
        "/tmp/sock",
    );
    assert!(
        invalid_scope_type[0]["error"]
            .as_str()
            .unwrap()
            .contains("Argument 3 to 'name' must be a string")
    );
}

#[test]
fn query_lock_timeout_controls_snapshot_lock_waits() {
    let root = temp_root("query-lock-timeout");
    std::fs::write(root.join("tracked.txt"), b"tracked").unwrap();
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let root_resolution = state
        .roots_for_test()
        .resolve_existing(&root)
        .unwrap()
        .unwrap();
    let view = root_resolution.root.view();

    let (ready_tx, ready_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let blocked_view = view.clone();
    let blocker =
        thread::spawn(move || blocked_view.hold_query_lock_for_test(ready_tx, release_rx));
    ready_rx.recv().unwrap();

    let zero_timeout = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"], "lock_timeout": 0, "sync_timeout": 0}),
        ],
        "/tmp/sock",
    );
    assert!(
        zero_timeout[0]["error"]
            .as_str()
            .unwrap()
            .contains("timed out waiting for view lock after 0 ms")
    );

    let short_timeout = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"], "lock_timeout": 10, "sync_timeout": 0}),
        ],
        "/tmp/sock",
    );
    assert!(
        short_timeout[0]["error"]
            .as_str()
            .unwrap()
            .contains("timed out waiting for view lock after 10 ms")
    );

    release_tx.send(()).unwrap();
    blocker.join().unwrap();

    let (ready_tx, ready_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let blocked_view = view.clone();
    let blocker =
        thread::spawn(move || blocked_view.hold_query_lock_for_test(ready_tx, release_rx));
    ready_rx.recv().unwrap();

    let releaser = thread::spawn(move || {
        thread::sleep(Duration::from_millis(25));
        release_tx.send(()).unwrap();
    });
    let start = Instant::now();
    let default_timeout = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({"fields": ["name"], "sync_timeout": 0}),
        ],
        "/tmp/sock",
    );
    assert!(
        default_timeout[0].get("error").is_none(),
        "{default_timeout:?}"
    );
    assert_eq!(default_timeout[0]["files"], json!(["tracked.txt"]));
    assert!(
        start.elapsed() >= Duration::from_millis(20),
        "default query should wait for the held snapshot lock"
    );

    releaser.join().unwrap();
    blocker.join().unwrap();
}

#[test]
fn query_expression_case_sensitivity_and_match_flags_follow_upstream_contract() {
    let root = temp_root("query-expression-case-and-flags");
    std::fs::create_dir_all(root.join("src/inner")).unwrap();
    std::fs::write(root.join(".hidden.RS"), b"hidden").unwrap();
    std::fs::write(root.join("HelloFile"), b"x").unwrap();
    #[cfg(unix)]
    {
        // Windows forbids a literal '*' in filenames; unix-only fixture.
        std::fs::write(root.join("escape*star.h"), b"x").unwrap();
    }
    std::fs::write(root.join("src/inner/helper.TXT"), b"helper").unwrap();

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let match_case_insensitive = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({
                "fields": ["name"],
                "case_sensitive": false,
                "expression": ["match", "hello*", "basename"],
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(match_case_insensitive[0]["files"], json!(["HelloFile"]));

    let match_dotfiles = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({
                "fields": ["name"],
                "case_sensitive": false,
                "expression": ["match", "*.rs", "basename", {"includedotfiles": true}],
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(match_dotfiles[0]["files"], json!([".hidden.RS"]));

    #[cfg(unix)]
    {
        let match_noescape = state.handle_request(
            &[
                json!("query"),
                json!(root.clone()),
                json!({
                    "fields": ["name"],
                    "expression": ["match", "escape\\*star.h", "basename", {"noescape": false}],
                }),
            ],
            "/tmp/sock",
        );
        assert_eq!(match_noescape[0]["files"], json!(["escape*star.h"]));
    }

    let name_case_insensitive = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({
                "fields": ["name"],
                "case_sensitive": false,
                "expression": ["name", "SRC/INNER/HELPER.TXT", "wholename"],
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(
        name_case_insensitive[0]["files"],
        json!(["src/inner/helper.TXT"])
    );

    let pcre_case_insensitive = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({
                "fields": ["name"],
                "case_sensitive": false,
                "expression": ["pcre", "helper\\.txt$", "basename"],
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(
        pcre_case_insensitive[0]["files"],
        json!(["src/inner/helper.TXT"])
    );

    let dirname_case_insensitive = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({
                "fields": ["name"],
                "case_sensitive": false,
                "expression": ["dirname", "SRC", ["depth", "ge", 1]],
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(
        dirname_case_insensitive[0]["files"],
        json!(["src/inner/helper.TXT"])
    );
}

#[test]
fn query_match_wholename_excludes_hidden_path_components_by_default() {
    let root = temp_root("query-match-hidden-wholename");
    std::fs::create_dir_all(root.join("foo")).unwrap();
    std::fs::write(root.join("foo/.bar.c"), b"hidden").unwrap();
    std::fs::write(root.join("foo/baz.c"), b"visible").unwrap();

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let default_match = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({
                "fields": ["name"],
                "expression": ["match", "foo/*.c", "wholename"],
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(default_match[0]["files"], json!(["foo/baz.c"]));

    let dotfiles_enabled = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({
                "fields": ["name"],
                "expression": ["match", "foo/*.c", "wholename", {"includedotfiles": true}],
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(
        dotfiles_enabled[0]["files"],
        json!(["foo/.bar.c", "foo/baz.c"])
    );
}

#[test]
fn query_supports_boolean_expression_combinators() {
    let root = temp_root("query-boolean-expression-combinators");
    std::fs::create_dir_all(root.join("src/inner")).unwrap();
    std::fs::write(root.join("HelloFile"), b"x").unwrap();
    std::fs::write(root.join("hello.c"), b"x").unwrap();
    std::fs::write(root.join("src/inner/helper.TXT"), b"helper").unwrap();

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let path = json!([
        {"path": "HelloFile", "depth": 0},
        {"path": "hello.c", "depth": 0},
        {"path": "src/inner/helper.TXT", "depth": 0},
    ]);

    let allof_anyof_not = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({
                "fields": ["name"],
                "path": path.clone(),
                "expression": [
                    "allof",
                    ["type", "f"],
                    [
                        "anyof",
                        ["name", "HelloFile"],
                        ["imatch", "*.txt", "basename"]
                    ],
                    ["not", ["name", "hello.c"]]
                ],
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(
        allof_anyof_not[0]["files"],
        json!(["HelloFile", "src/inner/helper.TXT"])
    );

    let true_expression = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({
                "fields": ["name"],
                "path": path.clone(),
                "expression": "true",
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(
        true_expression[0]["files"],
        json!(["HelloFile", "hello.c", "src/inner/helper.TXT"])
    );

    let false_expression = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({
                "fields": ["name"],
                "path": path,
                "expression": "false",
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(false_expression[0]["files"], json!([]));
}

#[test]
fn query_supports_type_size_and_empty_terms() {
    let root = temp_root("query-phase5-file-kinds");
    std::fs::create_dir_all(root.join("empty-dir")).unwrap();
    std::fs::create_dir_all(root.join("nested")).unwrap();
    std::fs::write(root.join("zero.txt"), b"").unwrap();
    std::fs::write(root.join("nested/nonempty.txt"), b"nonempty").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join("zero.txt"), root.join("zero-link")).unwrap();

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let empty = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"], "expression": "empty"}),
        ],
        "/tmp/sock",
    );
    assert_eq!(empty[0]["files"], json!(["empty-dir", "zero.txt"]));

    let size = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"], "expression": ["size", "eq", 0]}),
        ],
        "/tmp/sock",
    );
    assert_eq!(size[0]["files"], json!(["zero.txt"]));

    let file_type_file = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"], "expression": ["type", "f"]}),
        ],
        "/tmp/sock",
    );
    assert_eq!(
        file_type_file[0]["files"],
        json!(["nested/nonempty.txt", "zero.txt"])
    );

    let file_type_dir = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name"], "expression": ["type", "d"]}),
        ],
        "/tmp/sock",
    );
    assert_eq!(file_type_dir[0]["files"], json!(["empty-dir", "nested"]));

    #[cfg(unix)]
    {
        let file_type_link = state.handle_request(
            &[
                json!("query"),
                json!(root),
                json!({"fields": ["name"], "expression": ["type", "l"]}),
            ],
            "/tmp/sock",
        );
        assert_eq!(file_type_link[0]["files"], json!(["zero-link"]));
    }
}

#[test]
fn query_since_numeric_timestamp_is_inclusive() {
    let root = temp_root("query-phase5-since-timestamp");
    std::fs::write(root.join("tracked.txt"), b"before").unwrap();
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;

    std::fs::write(root.join("tracked.txt"), b"after").unwrap();
    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: root.join("tracked.txt"),
            kind: FileChangeKind::Modify,
        }]),
    ));

    let response = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({
                "fields": ["name"],
                "expression": ["since", now, "oclock"],
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(response[0]["files"], json!(["tracked.txt"]));
}

#[test]
fn query_supports_stat_backed_since_expression_fields() {
    let root = temp_root("query-stat-backed-since-fields");
    std::fs::write(root.join("tracked.txt"), b"tracked").unwrap();
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    for field in ["mtime", "ctime"] {
        let matching = state.handle_request(
            &[
                json!("query"),
                json!(root.clone()),
                json!({"fields": ["name"], "expression": ["since", 0, field]}),
            ],
            "/tmp/sock",
        );
        assert_eq!(matching[0]["files"], json!(["tracked.txt"]));

        let non_matching = state.handle_request(
            &[
                json!("query"),
                json!(root.clone()),
                json!({"fields": ["name"], "expression": ["since", i64::MAX, field]}),
            ],
            "/tmp/sock",
        );
        assert_eq!(non_matching[0]["files"], json!([]));

        let invalid = state.handle_request(
            &[
                json!("query"),
                json!(root.clone()),
                json!({"fields": ["name"], "expression": ["since", "c:1:1", field]}),
            ],
            "/tmp/sock",
        );
        let message = invalid[0]["error"].as_str().unwrap();
        assert!(message.contains("failed to parse query:"));
        assert!(message.contains("requires a timestamp value"));
    }
}

#[cfg(unix)]
#[test]
fn query_defaults_fields_and_renders_scalar_stat_fields() {
    let root = temp_root("query-phase6-default-and-scalar-fields");
    std::fs::write(root.join("tracked.txt"), b"tracked-data").unwrap();

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let default_fields_response = state.handle_request(
        &[json!("query"), json!(root.clone()), json!({})],
        "/tmp/sock",
    );

    let default_files = default_fields_response[0]["files"].as_array().unwrap();
    assert_eq!(default_files.len(), 1);
    let default_file = default_files[0].as_object().unwrap();
    for key in ["name", "exists", "new", "size", "mode"] {
        assert!(
            default_file.contains_key(key),
            "missing default field: {key}"
        );
    }

    let scalar_fields_response = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({
                "fields": [
                    "name",
                    "uid",
                    "gid",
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
                    "ino",
                    "dev",
                    "nlink",
                    "type",
                ],
                "since": "n:phase6"
            }),
        ],
        "/tmp/sock",
    );

    let files = scalar_fields_response[0]["files"].as_array().unwrap();
    assert_eq!(files.len(), 1);
    let file = files[0].as_object().unwrap();
    let metadata = std::fs::symlink_metadata(root.join("tracked.txt")).unwrap();

    assert_eq!(file["name"], json!("tracked.txt"));
    assert_eq!(file["uid"], json!(metadata.uid()));
    assert_eq!(file["gid"], json!(metadata.gid()));
    assert_eq!(file["ino"], json!(metadata.ino()));
    assert_eq!(file["dev"], json!(metadata.dev()));
    assert_eq!(file["nlink"], json!(metadata.nlink()));
    assert_eq!(file["type"], json!("f"));

    let mtime_secs = file["mtime"].as_i64().unwrap();
    let mtime_ms = file["mtime_ms"].as_i64().unwrap();
    let mtime_us = file["mtime_us"].as_i64().unwrap();
    let mtime_ns = file["mtime_ns"].as_i64().unwrap();
    assert_eq!(mtime_secs, metadata.mtime());
    let expected_mtime_ns = metadata.mtime() * 1_000_000_000 + metadata.mtime_nsec();
    assert_eq!(mtime_ns, expected_mtime_ns);
    assert_eq!(mtime_ms / 1000, mtime_secs);
    assert_eq!(mtime_us / 1000, mtime_ms);
    assert_eq!(mtime_ns / 1000, mtime_us);
    let mtime_f = file["mtime_f"].as_f64().unwrap();
    let expected_mtime_f = metadata.mtime() as f64 + (metadata.mtime_nsec() as f64 * 1e-9);
    assert!((mtime_f - expected_mtime_f).abs() < 1e-6);

    let ctime_secs = file["ctime"].as_i64().unwrap();
    let ctime_ms = file["ctime_ms"].as_i64().unwrap();
    let ctime_us = file["ctime_us"].as_i64().unwrap();
    let ctime_ns = file["ctime_ns"].as_i64().unwrap();
    assert_eq!(ctime_secs, metadata.ctime());
    let expected_ctime_ns = metadata.ctime() * 1_000_000_000 + metadata.ctime_nsec();
    assert_eq!(ctime_ns, expected_ctime_ns);
    assert_eq!(ctime_ms / 1000, ctime_secs);
    assert_eq!(ctime_us / 1000, ctime_ms);
    assert_eq!(ctime_ns / 1000, ctime_us);
    let ctime_f = file["ctime_f"].as_f64().unwrap();
    let expected_ctime_f = metadata.ctime() as f64 + (metadata.ctime_nsec() as f64 * 1e-9);
    assert!((ctime_f - expected_ctime_f).abs() < 1e-6);
}

#[test]
fn query_singleton_fields_render_scalar_values_and_other_selections_objects() {
    let root = temp_root("query-singleton-field-shapes");
    std::fs::write(root.join("tracked.txt"), b"tracked-data").unwrap();

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    // `content.sha1hex` reads the file, which can advance atime on relatime
    // filesystems; keep it out of the reference query and check it separately.
    let reference_fields: Vec<&str> = vec![
        "name",
        "exists",
        "new",
        "size",
        "mode",
        "uid",
        "gid",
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
        "atime",
        "atime_ms",
        "atime_us",
        "atime_ns",
        "atime_f",
        "ino",
        "dev",
        "nlink",
        "type",
        "cclock",
        "oclock",
        "symlink_target",
    ];

    let reference = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": reference_fields.clone()}),
        ],
        "/tmp/sock",
    );
    let reference_file = reference[0]["files"][0]
        .as_object()
        .expect("multi-field query should render objects")
        .clone();
    assert_eq!(reference_file.len(), reference_fields.len());

    let mut singleton_fields = reference_fields.clone();
    singleton_fields.push("content.sha1hex");
    for field in singleton_fields {
        let response = state.handle_request(
            &[
                json!("query"),
                json!(root.clone()),
                json!({"fields": [field]}),
            ],
            "/tmp/sock",
        );
        let files = response[0]["files"].as_array().unwrap();
        assert_eq!(files.len(), 1, "field {field} should match one file");
        assert!(
            !files[0].is_object() && !files[0].is_array(),
            "singleton field {field} should render a scalar, got {}",
            files[0]
        );

        if field == "content.sha1hex" {
            let hash = files[0].as_str().unwrap();
            assert_eq!(hash.len(), 40, "content.sha1hex should be 40 hex digits");
            assert!(hash.chars().all(|ch| ch.is_ascii_hexdigit()));
        } else {
            assert_eq!(
                files[0], reference_file[field],
                "singleton field {field} should match the multi-field value"
            );
        }
    }

    let default_response = state.handle_request(
        &[json!("query"), json!(root.clone()), json!({})],
        "/tmp/sock",
    );
    let default_file = default_response[0]["files"][0].as_object().unwrap();
    for field in ["name", "exists", "new", "size", "mode"] {
        assert!(
            default_file.contains_key(field),
            "missing default field {field}"
        );
    }

    let empty_response = state.handle_request(
        &[json!("query"), json!(root.clone()), json!({"fields": []})],
        "/tmp/sock",
    );
    assert_eq!(empty_response[0]["files"], json!([{}]));

    let multi_response = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"fields": ["name", "size"]}),
        ],
        "/tmp/sock",
    );
    let multi_file = multi_response[0]["files"][0]
        .as_object()
        .expect("multiple fields should render objects");
    assert_eq!(multi_file.len(), 2);
    assert!(multi_file.contains_key("name"));
    assert!(multi_file.contains_key("size"));
}

#[cfg(unix)]
#[test]
fn query_size_field_reports_directory_stat_size() {
    let root = temp_root("query-dir-size");
    std::fs::create_dir(root.join("nested")).unwrap();
    let nested_metadata = std::fs::metadata(root.join("nested")).unwrap();

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let response = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({
                "fields": ["name", "size", "type"],
                "expression": ["type", "d"],
            }),
        ],
        "/tmp/sock",
    );

    let files = response[0]["files"].as_array().unwrap();
    let nested = files
        .iter()
        .find(|entry| entry["name"] == json!("nested"))
        .unwrap()
        .as_object()
        .unwrap();
    assert_eq!(nested["type"], json!("d"));
    assert_eq!(nested["size"], json!(nested_metadata.len()));
}

#[cfg(unix)]
#[test]
fn query_renders_symlink_target_for_links_and_null_for_non_links() {
    let root = temp_root("query-phase6-symlink-target");
    std::fs::write(root.join("target.txt"), b"target").unwrap();
    symlink("target.txt", root.join("target-link")).unwrap();

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let response = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({
                "fields": ["name", "symlink_target"],
            }),
        ],
        "/tmp/sock",
    );

    let files = response[0]["files"].as_array().unwrap();
    let target = files
        .iter()
        .find(|entry| entry["name"] == json!("target-link"))
        .unwrap();
    let non_link = files
        .iter()
        .find(|entry| entry["name"] == json!("target.txt"))
        .unwrap();

    assert_eq!(target["symlink_target"], json!("target.txt"));
    assert_eq!(non_link["symlink_target"], Value::Null);
}

#[cfg(unix)]
#[test]
fn query_renders_sha1hex_with_null_and_error_shapes() {
    let root = temp_root("query-phase6-content-sha1hex");
    std::fs::write(root.join("hashed.txt"), b"watchman").unwrap();
    std::fs::create_dir_all(root.join("dir-only")).unwrap();

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let before_delete_clock = state.handle_request(
        &[
            json!("clock"),
            json!(root.clone()),
            json!({"sync_timeout": 0}),
        ],
        "/tmp/sock",
    )[0]["clock"]
        .as_str()
        .unwrap()
        .to_string();

    std::fs::remove_file(root.join("hashed.txt")).unwrap();
    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: root.join("hashed.txt"),
            kind: FileChangeKind::Delete,
        }]),
    ));

    let deleted_only = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({
                "fields": ["name", "content.sha1hex"],
                "since": before_delete_clock,
            }),
        ],
        "/tmp/sock",
    );

    let files = deleted_only[0]["files"].as_array().unwrap();
    let deleted = files
        .iter()
        .find(|entry| entry["name"] == json!("hashed.txt"))
        .unwrap();
    assert_eq!(deleted["content.sha1hex"], Value::Null);

    let directory_response = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({
                "fields": ["name", "content.sha1hex"],
                "expression": ["name", "dir-only"],
            }),
        ],
        "/tmp/sock",
    );
    let directory_file = &directory_response[0]["files"].as_array().unwrap()[0];
    assert_eq!(directory_file["content.sha1hex"], Value::Null);

    std::fs::write(root.join("permission-denied.txt"), b"forbidden").unwrap();
    let mut denied_perms = std::fs::metadata(root.join("permission-denied.txt"))
        .unwrap()
        .permissions();
    use std::os::unix::fs::PermissionsExt;
    denied_perms.set_mode(0o000);
    std::fs::set_permissions(root.join("permission-denied.txt"), denied_perms).unwrap();
    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: root.join("permission-denied.txt"),
            kind: FileChangeKind::Create,
        }]),
    ));

    let error_response = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({
                "fields": ["name", "content.sha1hex"],
                "expression": ["name", "permission-denied.txt"],
            }),
        ],
        "/tmp/sock",
    );

    let error_file = &error_response[0]["files"].as_array().unwrap()[0];
    let hash_error = error_file["content.sha1hex"].as_object().unwrap();
    assert!(hash_error.contains_key("error"));
    assert!(!hash_error["error"].as_str().unwrap().is_empty());

    let mut restored = std::fs::metadata(root.join("permission-denied.txt"))
        .unwrap()
        .permissions();
    restored.set_mode(0o644);
    std::fs::set_permissions(root.join("permission-denied.txt"), restored).unwrap();
}

#[cfg(unix)]
#[test]
fn query_content_sha1hex_invalidates_after_cached_modify_and_remove() {
    let root = temp_root("query-phase8-content-sha1hex-invalidation");
    let file = root.join("hashed.txt");
    std::fs::write(&file, b"one\n").unwrap();

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let query = [
        json!("query"),
        json!(root.clone()),
        json!({
            "expression": ["name", "hashed.txt"],
            "fields": ["name", "content.sha1hex"],
        }),
    ];

    let first = state.handle_request(&query, "/tmp/sock");
    let first_hash = first[0]["files"].as_array().unwrap()[0]["content.sha1hex"].clone();
    assert_eq!(first_hash, json!(sha1_hex(b"one\n")));

    let second = state.handle_request(&query, "/tmp/sock");
    assert_eq!(
        second[0]["files"].as_array().unwrap()[0]["content.sha1hex"],
        first_hash
    );

    let warm_stats = state.handle_request(
        &[json!("debug-contenthash"), json!(root.clone())],
        "/tmp/sock",
    );
    assert_eq!(warm_stats[0]["cacheHit"], 1);
    assert_eq!(warm_stats[0]["size"], 1);

    std::thread::sleep(Duration::from_millis(5));
    std::fs::write(&file, b"updated contents\n").unwrap();
    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: file.clone(),
            kind: FileChangeKind::Modify,
        }]),
    ));

    let modified = state.handle_request(&query, "/tmp/sock");
    let modified_hash = modified[0]["files"].as_array().unwrap()[0]["content.sha1hex"].clone();
    assert_eq!(modified_hash, json!(sha1_hex(b"updated contents\n")));
    assert_ne!(modified_hash, first_hash);

    let before_delete_clock = state.handle_request(
        &[
            json!("clock"),
            json!(root.clone()),
            json!({"sync_timeout": 0}),
        ],
        "/tmp/sock",
    )[0]["clock"]
        .as_str()
        .unwrap()
        .to_string();

    std::fs::remove_file(&file).unwrap();
    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: file,
            kind: FileChangeKind::Delete,
        }]),
    ));

    let deleted = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({
                "expression": ["name", "hashed.txt"],
                "fields": ["name", "content.sha1hex"],
                "since": before_delete_clock,
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(
        deleted[0]["files"].as_array().unwrap()[0]["content.sha1hex"],
        Value::Null
    );
}

#[cfg(unix)]
#[test]
fn query_symlink_target_invalidates_after_cached_retarget() {
    let root = temp_root("query-phase8-symlink-target-invalidation");
    std::fs::write(root.join("target-a.txt"), b"a").unwrap();
    std::fs::write(root.join("longer-target-b.txt"), b"b").unwrap();
    let link = root.join("target-link");
    symlink("target-a.txt", &link).unwrap();

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let query = [
        json!("query"),
        json!(root.clone()),
        json!({
            "expression": ["name", "target-link"],
            "fields": ["name", "symlink_target"],
        }),
    ];

    let first = state.handle_request(&query, "/tmp/sock");
    assert_eq!(
        first[0]["files"].as_array().unwrap()[0]["symlink_target"],
        json!("target-a.txt")
    );

    let second = state.handle_request(&query, "/tmp/sock");
    assert_eq!(
        second[0]["files"].as_array().unwrap()[0]["symlink_target"],
        json!("target-a.txt")
    );

    let warm_stats = state.handle_request(
        &[json!("debug-symlink-target-cache"), json!(root.clone())],
        "/tmp/sock",
    );
    assert_eq!(warm_stats[0]["cacheHit"], 1);
    assert_eq!(warm_stats[0]["size"], 1);

    std::thread::sleep(Duration::from_millis(5));
    std::fs::remove_file(&link).unwrap();
    symlink("longer-target-b.txt", &link).unwrap();
    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: link,
            kind: FileChangeKind::Modify,
        }]),
    ));

    let retargeted = state.handle_request(&query, "/tmp/sock");
    assert_eq!(
        retargeted[0]["files"].as_array().unwrap()[0]["symlink_target"],
        json!("longer-target-b.txt")
    );
}

#[test]
fn since_command_returns_default_object_fields_for_null_clock() {
    let root = temp_root("since-command");
    std::fs::write(root.join("tracked.txt"), b"tracked").unwrap();
    let metadata = std::fs::metadata(root.join("tracked.txt")).unwrap();
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let response = state.handle_request(
        &[json!("since"), json!(root), json!("c:0:0:0:0")],
        "/tmp/sock",
    );

    assert_eq!(response[0]["is_fresh_instance"], json!(true));
    assert!(response[0].get("debug").is_none());
    let files = response[0]["files"].as_array().unwrap();
    assert_eq!(files.len(), 1);
    let file = files[0].as_object().unwrap();
    assert_eq!(file["name"], json!("tracked.txt"));
    assert_eq!(file["exists"], json!(true));
    assert_eq!(file["new"], json!(true));
    assert_eq!(file["size"], json!(metadata.len()));
    assert_eq!(file["mode"], json!(metadata.mode()));
    for key in [
        "uid", "gid", "ino", "dev", "nlink", "cclock", "oclock", "ctime", "mtime",
    ] {
        assert!(
            file.get(key).is_some(),
            "expected default since field {key} to be present"
        );
    }
}

#[test]
fn since_command_filters_with_optional_patterns_argument() {
    let root = temp_root("since-command-patterns");
    std::fs::write(root.join("changed.rs"), b"before").unwrap();
    std::fs::write(root.join("changed.txt"), b"before").unwrap();
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let clock =
        state.handle_request(&[json!("clock"), json!(root.clone())], "/tmp/sock")[0]["clock"]
            .as_str()
            .unwrap()
            .to_string();

    std::fs::write(root.join("changed.rs"), b"after").unwrap();
    std::fs::write(root.join("changed.txt"), b"after").unwrap();
    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![
            FileChange {
                path: root.join("changed.rs"),
                kind: FileChangeKind::Modify,
            },
            FileChange {
                path: root.join("changed.txt"),
                kind: FileChangeKind::Modify,
            },
        ]),
    ));

    let response = state.handle_request(
        &[json!("since"), json!(root), json!(clock), json!("*.rs")],
        "/tmp/sock",
    );

    let files = response[0]["files"].as_array().unwrap();
    assert_eq!(files.len(), 1);
    let file = files[0].as_object().unwrap();
    assert_eq!(file["name"], json!("changed.rs"));
    assert_eq!(file["exists"], json!(true));
    assert_eq!(file["new"], json!(false));
}

fn temp_root(name: &str) -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!(
        "watchman-server-query-semantics-{}-{}",
        std::process::id(),
        name
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    // The daemon canonicalizes watched roots, so fixtures compare against the
    // canonical path on platforms where the temp dir is a symlink.
    std::fs::canonicalize(&root).unwrap()
}

fn wait_until(mut retries: usize, mut predicate: impl FnMut() -> bool) {
    while retries > 0 {
        if predicate() {
            return;
        }
        retries -= 1;
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    panic!("condition was not met before timeout");
}

fn expected_root_case_sensitivity(root: &std::path::Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let canonical = std::fs::canonicalize(root).unwrap();
        let path = CString::new(canonical.as_os_str().as_bytes()).unwrap();
        let result = unsafe { libc::pathconf(path.as_ptr(), libc::_PC_CASE_SENSITIVE) };
        assert_ne!(result, -1, "pathconf(_PC_CASE_SENSITIVE) should succeed");
        result != 0
    }

    #[cfg(target_os = "windows")]
    {
        let _ = root;
        false
    }

    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        detect_case_sensitivity(root).unwrap()
    }
}

#[cfg(unix)]
fn sha1_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha1::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>()
}

#[cfg(unix)]
fn query_names(state: &mut ProtocolState, root: &std::path::PathBuf) -> Vec<serde_json::Value> {
    let response = state.handle_request(
        &[json!("query"), json!(root), json!({"fields": ["name"]})],
        "/tmp/sock",
    );
    response[0]["files"].as_array().unwrap().clone()
}

/// Recovers the path bytes a query rendered: valid UTF-8 is an ordinary string,
/// anything else is the protocol's explicit byte-string value.
#[cfg(unix)]
fn rendered_path(value: &serde_json::Value) -> Option<Vec<u8>> {
    if let Some(text) = value.as_str() {
        return Some(text.as_bytes().to_vec());
    }
    watchman::protocol_value::as_byte_string(value)
}

// Two filenames that differ only in a byte that is not valid UTF-8 must remain
// distinct through query rendering; collapsing either one to U+FFFD would alias
// them into the same result.
#[cfg(unix)]
#[test]
fn query_renders_distinct_invalid_utf8_names_without_replacement_aliasing() {
    use std::os::unix::ffi::OsStrExt;

    let root = temp_root("query-invalid-utf8-names");
    // APFS on macOS rejects non-UTF-8 path components with EILSEQ before any
    // product code runs, so this scenario only applies where they exist.
    if !byte_paths::supported(&root) {
        return;
    }
    std::fs::write(root.join(OsStr::from_bytes(b"bad\xff")), b"ff").unwrap();
    std::fs::write(root.join(OsStr::from_bytes(b"bad\xfe")), b"fe").unwrap();

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let names: Vec<Vec<u8>> = query_names(&mut state, &root)
        .iter()
        .map(|value| rendered_path(value).expect("rendered name"))
        .collect();
    assert_eq!(
        names.len(),
        2,
        "both invalid-UTF-8 names should be returned"
    );
    assert_ne!(
        names[0], names[1],
        "distinct invalid-UTF-8 names must not alias after rendering"
    );
    assert!(
        names.contains(&b"bad\xff".to_vec()),
        "byte 0xff should stay distinct, got {names:?}"
    );
    assert!(
        names.contains(&b"bad\xfe".to_vec()),
        "byte 0xfe should stay distinct, got {names:?}"
    );
}

// A name expression whose pattern contains U+FFFD must not match every
// non-UTF-8 name that a lossy conversion would have collapsed to U+FFFD.
#[cfg(unix)]
#[test]
fn query_name_matching_does_not_alias_invalid_utf8_through_replacement_char() {
    use std::os::unix::ffi::OsStrExt;

    let root = temp_root("query-invalid-utf8-matching");
    // APFS on macOS rejects non-UTF-8 path components with EILSEQ before any
    // product code runs, so this scenario only applies where they exist.
    if !byte_paths::supported(&root) {
        return;
    }
    std::fs::write(root.join(OsStr::from_bytes(b"bad\xff")), b"ff").unwrap();
    std::fs::write(root.join(OsStr::from_bytes(b"bad\xfe")), b"fe").unwrap();
    std::fs::write(root.join("bad.txt"), b"plain").unwrap();

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let replacement = "bad\u{FFFD}";
    for expression in [
        json!(["name", replacement]),
        json!(["iname", replacement]),
        json!(["pcre", replacement]),
    ] {
        let response = state.handle_request(
            &[
                json!("query"),
                json!(root.clone()),
                json!({"expression": expression}),
            ],
            "/tmp/sock",
        );
        assert_eq!(
            response[0]["files"].as_array().unwrap().len(),
            0,
            "U+FFFD pattern must not match invalid-UTF-8 names via lossy conversion"
        );
    }
}

// On Unix a backslash is an ordinary filename byte, not a directory separator:
// matching and rendering must treat `dir\file` and `dir/file` as distinct.
#[cfg(unix)]
#[test]
fn unix_backslash_is_a_filename_character_for_matching_and_output() {
    let root = temp_root("query-backslash-name");
    std::fs::write(root.join("dir\\file"), b"backslash").unwrap();
    std::fs::write(root.join("dir-file"), b"dash").unwrap();

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    for (pattern, scope, expected) in [
        ("dir\\file", "wholename", 1),
        ("dir/file", "wholename", 0),
        ("dir\\file", "basename", 1),
        ("dir/file", "basename", 0),
    ] {
        let response = state.handle_request(
            &[
                json!("query"),
                json!(root.clone()),
                json!({"expression": ["name", pattern, scope]}),
            ],
            "/tmp/sock",
        );
        assert_eq!(
            response[0]["files"].as_array().unwrap().len(),
            expected,
            "name {pattern:?} ({scope}) should match {expected} file(s)"
        );
    }

    let names: Vec<Vec<u8>> = query_names(&mut state, &root)
        .iter()
        .map(|value| rendered_path(value).expect("rendered name"))
        .collect();
    assert!(
        names.contains(&b"dir\\file".to_vec()),
        "rendered name must keep the literal backslash, got {names:?}"
    );
    assert!(
        !names.contains(&b"dir/file".to_vec()),
        "no filename should be rewritten to a forward slash"
    );
}

// A symlink target is an opaque byte string on Unix and must survive rendering
// without replacement-character aliasing.
#[cfg(unix)]
#[test]
fn query_symlink_target_preserves_invalid_utf8_bytes() {
    use std::os::unix::ffi::OsStrExt;

    let root = temp_root("query-invalid-utf8-symlink-target");
    symlink(OsStr::from_bytes(b"target\xff"), root.join("link_ff")).unwrap();
    symlink(OsStr::from_bytes(b"target\xfe"), root.join("link_fe")).unwrap();

    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    let response = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({"fields": ["name", "symlink_target"]}),
        ],
        "/tmp/sock",
    );
    let files = response[0]["files"].as_array().unwrap();
    assert_eq!(files.len(), 2);
    let mut targets = Vec::new();
    for file in files {
        let name = rendered_path(&file["name"]).expect("rendered name");
        let target = rendered_path(&file["symlink_target"]).expect("rendered symlink target");
        targets.push((name, target));
    }
    targets.sort();
    assert_eq!(
        targets,
        vec![
            (b"link_fe".to_vec(), b"target\xfe".to_vec()),
            (b"link_ff".to_vec(), b"target\xff".to_vec()),
        ]
    );
}
