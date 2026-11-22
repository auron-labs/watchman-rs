/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(test)]
use std::path::{Path, PathBuf};

use serde_json::json;
use tempfile::TempDir;
use watchman::protocol::ProtocolState;
use watchman::session::ClientSession;
use watchman::subscription::SubscriptionEntry;
use watchman::watcher::{FileChange, FileChangeKind, WatcherOutcome};

mod common;

#[test]
fn drop_policy_discards_changes_made_while_the_state_is_asserted() {
    let dir = common::temp_dir();
    let root = common::subdir(&dir, "root");
    let mut state = ProtocolState::default();
    let mut session = ClientSession::default();
    send(&mut state, &mut session, &json!(["watch", root]));
    send(
        &mut state,
        &mut session,
        &json!(["subscribe", root, "sub_drop", {"fields": ["name"], "drop": ["busy"]}]),
    );
    send(
        &mut state,
        &mut session,
        &json!(["state-enter", root, {"name": "busy"}]),
    );

    create_file(&mut state, &root, "dropped.txt");
    let flush = json!(["flush-subscriptions", root, {"sync_timeout": 0}]);
    let while_busy = send(&mut state, &mut session, &flush);
    assert_eq!(
        while_busy.len(),
        1,
        "no delivery while busy: {while_busy:?}"
    );
    assert_eq!(while_busy[0]["dropped"], json!(["sub_drop"]));

    send(
        &mut state,
        &mut session,
        &json!(["state-leave", root, {"name": "busy"}]),
    );
    create_file(&mut state, &root, "kept.txt");
    let after_leave = send(&mut state, &mut session, &flush);
    assert_eq!(after_leave[0]["files"], json!(["kept.txt"]));
    // Dropping fast-forwarded the subscription past the discarded change.
    assert_eq!(after_leave[0]["since"], while_busy[0]["clock"]);
}

#[test]
fn flush_subscriptions_bypasses_defer_and_reports_dropped() {
    let dir = common::temp_dir();
    let root = common::subdir(&dir, "flush-subscriptions");
    let mut state = ProtocolState::default();
    let mut session = ClientSession::default();
    let _ = state.handle_request_for_session(
        &mut session,
        &[json!("watch"), json!(root.clone())],
        "/tmp/sock",
    );
    let subscribe = state
        .handle_request_for_session(
            &mut session,
            &[
                json!("subscribe"),
                json!(root.clone()),
                json!("sub_flush"),
                json!({"fields": ["name"], "defer": ["state"]}),
            ],
            "/tmp/sock",
        )
        .envelopes();
    let initial_clock = subscribe[1]["clock"].as_str().unwrap().to_string();

    let _ = state
        .handle_request_for_session(
            &mut session,
            &[
                json!("state-enter"),
                json!(root),
                json!({"name": "state", "metadata": "meta!"}),
            ],
            "/tmp/sock",
        )
        .envelopes();

    assert!(state.apply_watcher_outcome_for_test(
        &root,
        watchman::watcher::WatcherOutcome::ApplyEvents(vec![watchman::watcher::FileChange {
            path: root.join("changed.txt"),
            kind: watchman::watcher::FileChangeKind::Create,
        }]),
    ));

    let flushed = state
        .handle_request_for_session(
            &mut session,
            &[
                json!("flush-subscriptions"),
                json!(root.clone()),
                json!({"sync_timeout": 0}),
            ],
            "/tmp/sock",
        )
        .envelopes();
    assert_eq!(flushed.len(), 2);
    assert_eq!(flushed[0]["subscription"], "sub_flush");
    assert_eq!(flushed[0]["files"], json!(["changed.txt"]));
    assert_eq!(flushed[0]["since"], json!(initial_clock));
    assert_eq!(flushed[1]["synced"], json!(["sub_flush"]));
    assert_eq!(flushed[1]["no_sync_needed"], json!([]));
    assert_eq!(flushed[1]["dropped"], json!([]));
}

#[test]
fn subscription_delivery_uses_query_freshness_for_initial_and_empty_recrawl_batches() {
    let dir = common::temp_dir();
    let root = common::subdir(&dir, "fresh-recrawl");
    std::fs::write(
        root.join(".watchmanconfig"),
        br#"{"suppress_recrawl_warnings":true}"#,
    )
    .unwrap();
    std::fs::write(root.join("tracked.txt"), b"before").unwrap();

    let mut state = ProtocolState::default();
    let mut session = ClientSession::default();
    let _ = state.handle_request_for_session(
        &mut session,
        &[json!("watch"), json!(root.clone())],
        "/tmp/sock",
    );
    std::fs::write(root.join("tracked.txt"), b"after").unwrap();
    assert!(state.apply_watcher_outcome_for_test(
        &root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: root.join("tracked.txt"),
            kind: FileChangeKind::Modify,
        }]),
    ));

    let initial = state
        .handle_request_for_session(
            &mut session,
            &[
                json!("subscribe"),
                json!(root.clone()),
                json!("fresh_sub"),
                json!({
                    "fields": ["name"],
                    "since": "c:0:0:0:999",
                    "expression": ["name", "tracked.txt"],
                }),
            ],
            "/tmp/sock",
        )
        .envelopes();
    assert_eq!(initial[1]["is_fresh_instance"], json!(true));
    assert_eq!(initial[1]["files"], json!(["tracked.txt"]));

    state.reconcile_daemon_session_subscriptions(1, &mut session);
    std::fs::remove_file(root.join("tracked.txt")).unwrap();
    let _ = state.handle_request_for_session(
        &mut session,
        &[json!("debug-recrawl"), json!(root.clone())],
        "/tmp/sock",
    );
    assert!(state.apply_watcher_outcome_for_test(&root, WatcherOutcome::ApplyEvents(Vec::new()),));
    assert!(!state.drain_daemon_session_unilateral(1, &mut session));

    let deliveries = session.poll_unilateral();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0]["is_fresh_instance"], json!(true));
    assert!(deliveries[0].get("files").is_none());
    assert!(deliveries[0].get("warning").is_none());
}

#[test]
fn state_enter_leave_and_asserted_states_are_exposed() {
    let dir = common::temp_dir();
    let root = common::subdir(&dir, "asserted-states");
    let mut state = ProtocolState::default();
    let mut session = ClientSession::default();
    let _ = state.handle_request_for_session(
        &mut session,
        &[json!("watch"), json!(root.clone())],
        "/tmp/sock",
    );
    let _ = state.handle_request_for_session(
        &mut session,
        &[
            json!("state-enter"),
            json!(root.clone()),
            json!({"name":"busy"}),
        ],
        "/tmp/sock",
    );
    let subscribe = state
        .handle_request_for_session(
            &mut session,
            &[
                json!("subscribe"),
                json!(root.clone()),
                json!("sub_states"),
                json!({"fields": ["name"]}),
            ],
            "/tmp/sock",
        )
        .envelopes();
    let asserted = subscribe[0]["asserted-states"].as_array().unwrap();
    assert_eq!(asserted, &vec![json!("busy")]);

    let other_root = common::subdir(&dir, "asserted-states-other");
    let _ = state.handle_request_for_session(
        &mut session,
        &[json!("watch"), json!(other_root.clone())],
        "/tmp/sock",
    );
    let other_subscribe = state
        .handle_request_for_session(
            &mut session,
            &[
                json!("subscribe"),
                json!(other_root.clone()),
                json!("sub_states_other"),
                json!({"fields": ["name"]}),
            ],
            "/tmp/sock",
        )
        .envelopes();
    let other_asserted = other_subscribe[0]["asserted-states"].as_array().unwrap();
    assert_eq!(*other_asserted, Vec::<serde_json::Value>::new());

    let asserted_states = state
        .handle_request_for_session(
            &mut session,
            &[json!("debug-get-asserted-states"), json!(root.clone())],
            "/tmp/sock",
        )
        .envelopes();
    assert_eq!(asserted_states[0]["states"], json!(["busy"]));

    let defer_root = common::subdir(&dir, "asserted-states-defer");
    let _ = state.handle_request_for_session(
        &mut session,
        &[json!("watch"), json!(defer_root.clone())],
        "/tmp/sock",
    );
    let _ = state.handle_request_for_session(
        &mut session,
        &[
            json!("subscribe"),
            json!(defer_root.clone()),
            json!("sub_defer"),
            json!({"fields": ["name"], "defer": ["busy"]}),
        ],
        "/tmp/sock",
    );
    let entered = state
        .handle_request_for_session(
            &mut session,
            &[
                json!("state-enter"),
                json!(defer_root.clone()),
                json!({"name":"busy","metadata":"enter-meta"}),
            ],
            "/tmp/sock",
        )
        .envelopes();
    assert_eq!(entered[0]["state-enter"], json!("busy"));
    assert_eq!(entered[1]["subscription"], json!("sub_defer"));
    assert_eq!(entered[1]["state-enter"], json!("busy"));
    assert_eq!(entered[1]["metadata"], json!("enter-meta"));

    let left = state
        .handle_request_for_session(
            &mut session,
            &[json!("state-leave"), json!(root), json!({"name":"busy"})],
            "/tmp/sock",
        )
        .envelopes();
    assert_eq!(left[0]["state-leave"], json!("busy"));

    let defer_left = state
        .handle_request_for_session(
            &mut session,
            &[
                json!("state-leave"),
                json!(defer_root),
                json!({"name":"busy","metadata":"leave-meta"}),
            ],
            "/tmp/sock",
        )
        .envelopes();
    assert_eq!(defer_left[0]["state-leave"], json!("busy"));
    assert_eq!(defer_left[1]["subscription"], json!("sub_defer"));
    assert_eq!(defer_left[1]["state-leave"], json!("busy"));
    assert_eq!(defer_left[1]["metadata"], json!("leave-meta"));
}

#[test]
fn state_enter_leave_accept_bare_string_and_drive_subscription_pdus() {
    let dir = common::temp_dir();
    let root = common::subdir(&dir, "asserted-states-string");
    let mut state = ProtocolState::default();
    let mut session = ClientSession::default();
    let _ = state.handle_request_for_session(
        &mut session,
        &[json!("watch"), json!(root.clone())],
        "/tmp/sock",
    );
    let _ = state.handle_request_for_session(
        &mut session,
        &[
            json!("subscribe"),
            json!(root.clone()),
            json!("sub_defer_string"),
            json!({"fields": ["name"], "defer": ["busy"]}),
        ],
        "/tmp/sock",
    );

    let entered = state
        .handle_request_for_session(
            &mut session,
            &[json!("state-enter"), json!(root.clone()), json!("busy")],
            "/tmp/sock",
        )
        .envelopes();
    assert_eq!(entered[0]["state-enter"], json!("busy"));
    assert_eq!(entered[1]["subscription"], json!("sub_defer_string"));
    assert_eq!(entered[1]["state-enter"], json!("busy"));

    let asserted_states = state
        .handle_request_for_session(
            &mut session,
            &[json!("debug-get-asserted-states"), json!(root.clone())],
            "/tmp/sock",
        )
        .envelopes();
    assert_eq!(asserted_states[0]["states"], json!(["busy"]));

    let left = state
        .handle_request_for_session(
            &mut session,
            &[json!("state-leave"), json!(root), json!("busy")],
            "/tmp/sock",
        )
        .envelopes();
    assert_eq!(left[0]["state-leave"], json!("busy"));
    assert_eq!(left[1]["subscription"], json!("sub_defer_string"));
    assert_eq!(left[1]["state-leave"], json!("busy"));
}

#[test]
fn duplicate_subscription_names_must_be_unique_and_unsubscribe_cleanup_do_not_leave_zombies() {
    let dir = common::temp_dir();
    let root = common::subdir(&dir, "dup");
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    let _ = state.handle_request(
        &[
            json!("subscribe"),
            json!(root.clone()),
            json!("sub_dup"),
            json!({"fields": ["name"]}),
        ],
        "/tmp/sock",
    );
    let dup = state.handle_request(
        &[
            json!("subscribe"),
            json!(root.clone()),
            json!("sub_dup"),
            json!({"fields": ["name"]}),
        ],
        "/tmp/sock",
    );
    assert!(dup[0]["warning"].as_str().unwrap().contains("not unique"));

    let _ = state.handle_request(
        &[json!("unsubscribe"), json!(root), json!("sub_dup")],
        "/tmp/sock",
    );
    assert_eq!(state.subscription_since_for_test("sub_dup"), None);
}

#[test]
fn duplicate_subscribe_warns_and_replaces_the_query_with_initial_results() {
    let dir = common::temp_dir();
    let root = configured_temp_root(
        &dir,
        "duplicate-warning-default",
        br#"{"enforce_unique_subscription_names":false}
"#,
    );
    let mut state = ProtocolState::default();
    let mut session = ClientSession::default();
    std::fs::write(root.join("lemon"), b"original").unwrap();
    std::fs::write(root.join("banana"), b"replacement").unwrap();

    let _ = state.handle_request_for_session(
        &mut session,
        &[json!("watch-project"), json!(root.clone())],
        "/tmp/sock",
    );
    let _ = subscribe_with_query(
        &mut state,
        &mut session,
        &root,
        json!({"fields": ["name"], "expression": ["name", "lemon"]}),
    );
    let duplicate = state
        .handle_request_for_session(
            &mut session,
            &[
                json!("subscribe"),
                json!(root.clone()),
                json!("sub"),
                json!({"fields": ["name"], "expression": ["name", "banana"]}),
            ],
            "/tmp/sock",
        )
        .envelopes();

    assert_eq!(duplicate.len(), 2);
    assert_eq!(duplicate[0]["version"], json!(watchman::PROTOCOL_VERSION));
    assert_eq!(duplicate[0]["subscribe"], json!("sub"));
    assert!(duplicate[0].get("clock").is_some());
    assert_eq!(duplicate[0]["asserted-states"], json!([]));
    assert_eq!(
        duplicate[0]["warning"],
        json!("subscription name 'sub' is not unique")
    );
    assert!(duplicate[0].get("error").is_none());
    assert!(duplicate[0].get("unilateral").is_none());

    assert_eq!(duplicate[1]["subscription"], "sub");
    assert_eq!(duplicate[1]["files"], json!(["banana"]));
    assert_eq!(session.subscriptions().subscriptions.len(), 1);
    assert_eq!(
        session.subscriptions().subscriptions["sub"].query["expression"],
        json!(["name", "banana"]),
    );
}

#[test]
fn invalid_subscribe_is_rejected_before_registration_and_same_name_can_retry() {
    let dir = common::temp_dir();
    let root = common::subdir(&dir, "invalid-retry");
    std::fs::write(root.join("tracked.txt"), b"tracked").unwrap();
    let mut state = ProtocolState::default();
    let mut session = ClientSession::default();
    let _ = state.handle_request_for_session(
        &mut session,
        &[json!("watch"), json!(root.clone())],
        "/tmp/sock",
    );

    let invalid = state
        .handle_request_for_session(
            &mut session,
            &[
                json!("subscribe"),
                json!(root.clone()),
                json!("retry"),
                json!({"fields": ["name"], "expression": ["unknown"]}),
            ],
            "/tmp/sock",
        )
        .envelopes();
    assert_eq!(invalid.len(), 1);
    assert!(
        invalid[0]["error"]
            .as_str()
            .is_some_and(|error| error.starts_with("watchman::QueryParseError:"))
    );
    assert!(invalid[0].get("subscribe").is_none());
    assert!(invalid[0].get("unilateral").is_none());
    assert!(!session.has_seen_subscription("retry"));
    assert!(session.subscriptions().subscriptions.is_empty());
    assert_eq!(session.poll_unilateral(), [] as [serde_json::Value; 0]);

    let valid = state
        .handle_request_for_session(
            &mut session,
            &[
                json!("subscribe"),
                json!(root.clone()),
                json!("retry"),
                json!({"fields": ["name"], "expression": ["name", "tracked.txt"]}),
            ],
            "/tmp/sock",
        )
        .envelopes();
    assert_eq!(valid.len(), 2);
    assert_eq!(valid[0]["subscribe"], json!("retry"));
    assert_eq!(valid[1]["subscription"], json!("retry"));
    assert_eq!(valid[1]["is_fresh_instance"], json!(true));
    assert!(session.subscriptions().subscriptions.contains_key("retry"));

    let invalid_option = state
        .handle_request_for_session(
            &mut session,
            &[
                json!("subscribe"),
                json!(root),
                json!("invalid-option"),
                json!({"fields": ["name"], "defer": "not-an-array"}),
            ],
            "/tmp/sock",
        )
        .envelopes();
    assert_eq!(invalid_option.len(), 1);
    assert_eq!(
        invalid_option[0]["error"],
        json!(
            "watchman::QueryParseError: failed to parse query: defer field must be an array of strings"
        )
    );
    assert!(
        !session
            .subscriptions()
            .subscriptions
            .contains_key("invalid-option")
    );
    assert!(!session.has_seen_subscription("invalid-option"));

    let invalid_name = state
        .handle_request_for_session(
            &mut session,
            &[
                json!("subscribe"),
                json!(root),
                json!(42),
                json!({"fields": ["name"]}),
            ],
            "/tmp/sock",
        )
        .envelopes();
    assert_eq!(invalid_name.len(), 1);
    assert_eq!(
        invalid_name[0]["error"],
        json!("expected 2nd parameter to be subscription name")
    );
}

#[test]
fn duplicate_subscribe_with_enforcement_returns_error_and_preserves_original_subscription() {
    let dir = common::temp_dir();
    let root = configured_temp_root(
        &dir,
        "duplicate-warning-enforced",
        br#"{"enforce_unique_subscription_names":true}
"#,
    );
    let mut state = ProtocolState::default();
    let mut session = ClientSession::default();

    let _ = state.handle_request_for_session(
        &mut session,
        &[json!("watch-project"), json!(root.clone())],
        "/tmp/sock",
    );
    let original = subscribe_with_query(
        &mut state,
        &mut session,
        &root,
        json!({"fields": ["name"], "expression": ["name", "lemon"]}),
    );
    let duplicate = state
        .handle_request_for_session(
            &mut session,
            &[
                json!("subscribe"),
                json!(root.clone()),
                json!("sub"),
                json!({"fields": ["name"], "expression": ["name", "banana"]}),
            ],
            "/tmp/sock",
        )
        .envelopes();

    assert_eq!(duplicate.len(), 1);
    assert_eq!(duplicate[0]["version"], json!(watchman::PROTOCOL_VERSION));
    assert_eq!(
        duplicate[0]["error"],
        json!("subscription name 'sub' is not unique")
    );
    assert!(duplicate[0].get("subscribe").is_none());
    assert!(duplicate[0].get("warning").is_none());
    assert!(duplicate[0].get("unilateral").is_none());

    assert_subscription_preserved(&session, &original);
}

#[test]
fn duplicate_subscribe_with_wrong_type_config_returns_error_and_preserves_original_subscription() {
    let dir = common::temp_dir();
    let root = configured_temp_root(
        &dir,
        "duplicate-warning-wrong-type",
        br#"{"enforce_unique_subscription_names":"yes"}
"#,
    );
    let mut state = ProtocolState::default();
    let mut session = ClientSession::default();

    let _ = state.handle_request_for_session(
        &mut session,
        &[json!("watch-project"), json!(root.clone())],
        "/tmp/sock",
    );
    let original = subscribe_with_query(
        &mut state,
        &mut session,
        &root,
        json!({"fields": ["name"], "expression": ["name", "lemon"]}),
    );
    let duplicate = state
        .handle_request_for_session(
            &mut session,
            &[
                json!("subscribe"),
                json!(root.clone()),
                json!("sub"),
                json!({"fields": ["name"], "expression": ["name", "banana"]}),
            ],
            "/tmp/sock",
        )
        .envelopes();

    assert_eq!(duplicate.len(), 1);
    assert_eq!(duplicate[0]["version"], json!(watchman::PROTOCOL_VERSION));
    assert_eq!(
        duplicate[0]["error"],
        json!(
            "failed to load config: Expected config value enforce_unique_subscription_names to be a boolean"
        )
    );
    assert!(duplicate[0].get("subscribe").is_none());
    assert!(duplicate[0].get("warning").is_none());
    assert!(duplicate[0].get("unilateral").is_none());

    assert_subscription_preserved(&session, &original);
}

#[test]
fn flush_validates_sync_timeout_and_subscription_selection() {
    let dir = common::temp_dir();
    let root = common::subdir(&dir, "flush-validate");
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    let _ = state.handle_request(
        &[
            json!("subscribe"),
            json!(root.clone()),
            json!("sub_validate"),
            json!({"fields": ["name"]}),
        ],
        "/tmp/sock",
    );

    let invalid_sync_timeout = state.handle_request(
        &[
            json!("flush-subscriptions"),
            json!(root.clone()),
            json!({"sync_timeout": "bad"}),
        ],
        "/tmp/sock",
    );
    assert!(
        invalid_sync_timeout[0]["error"]
            .as_str()
            .unwrap()
            .contains("must be an integer")
    );

    let negative_sync_timeout = state.handle_request(
        &[
            json!("flush-subscriptions"),
            json!(root.clone()),
            json!({"sync_timeout": -1}),
        ],
        "/tmp/sock",
    );
    assert!(
        negative_sync_timeout[0]["error"]
            .as_str()
            .unwrap()
            .contains("must be a non-negative integer")
    );

    let large_u64_sync_timeout = state.handle_request(
        &[
            json!("flush-subscriptions"),
            json!(root.clone()),
            json!({"sync_timeout": u64::MAX}),
        ],
        "/tmp/sock",
    );
    assert!(
        large_u64_sync_timeout[0]["error"]
            .as_str()
            .unwrap()
            .contains("must be <=")
    );

    let unknown_subscription = state.handle_request(
        &[
            json!("flush-subscriptions"),
            json!(root),
            json!({"subscriptions": ["missing"], "sync_timeout": 0}),
        ],
        "/tmp/sock",
    );
    assert!(
        unknown_subscription[0]["error"]
            .as_str()
            .unwrap()
            .contains("this client does not have a subscription named")
    );
}

#[test]
fn flush_subscriptions_rejects_non_object_third_arg_with_upstream_message() {
    let dir = common::temp_dir();
    let root = common::subdir(&dir, "flush-third-arg-shape");
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    let response = state.handle_request(
        &[
            json!("flush-subscriptions"),
            json!(root),
            json!("bad-third-arg"),
        ],
        "/tmp/sock",
    );
    assert_eq!(
        response[0]["error"],
        json!("'sync_timeout' must be an integer")
    );
}

#[test]
fn flush_subscriptions_cross_root_error_matches_upstream() {
    let dir = common::temp_dir();
    let first_root = common::subdir(&dir, "first-root");
    let second_root = common::subdir(&dir, "second-root");
    let mut state = ProtocolState::default();
    let mut session = ClientSession::default();
    let _ = state.handle_request_for_session(
        &mut session,
        &[json!("watch"), json!(first_root.clone())],
        "/tmp/sock",
    );
    let _ = state.handle_request_for_session(
        &mut session,
        &[json!("watch"), json!(second_root.clone())],
        "/tmp/sock",
    );
    let _ = state.handle_request_for_session(
        &mut session,
        &[
            json!("subscribe"),
            json!(second_root.clone()),
            json!("sub_other_root"),
            json!({"fields": ["name"]}),
        ],
        "/tmp/sock",
    );

    let response = state.handle_request_for_session(
        &mut session,
        &[
            json!("flush-subscriptions"),
            json!(first_root.clone()),
            json!({"subscriptions": ["sub_other_root"], "sync_timeout": 0}),
        ],
        "/tmp/sock",
    );
    let envelopes = response.envelopes();
    assert_eq!(
        envelopes[0]["error"],
        json!(format!(
            "subscription 'sub_other_root' is on root '{}' different from command root '{}'",
            second_root.display(),
            first_root.display()
        ))
    );
}

fn configured_temp_root(dir: &TempDir, name: &str, config: &[u8]) -> PathBuf {
    let root = common::subdir(dir, name);
    std::fs::write(root.join(".watchmanconfig"), config).unwrap();
    root
}

fn send(
    state: &mut ProtocolState,
    session: &mut ClientSession,
    request: &serde_json::Value,
) -> Vec<serde_json::Value> {
    state
        .handle_request_for_session(session, request.as_array().unwrap(), "/tmp/sock")
        .envelopes()
}

fn create_file(state: &mut ProtocolState, root: &Path, name: &str) {
    std::fs::write(root.join(name), b"x").unwrap();
    assert!(state.apply_watcher_outcome_for_test(
        root,
        WatcherOutcome::ApplyEvents(vec![FileChange {
            path: root.join(name),
            kind: FileChangeKind::Create,
        }]),
    ));
}

fn subscribe_with_query(
    state: &mut ProtocolState,
    session: &mut ClientSession,
    root: &std::path::Path,
    query: serde_json::Value,
) -> SubscriptionEntry {
    let response = state
        .handle_request_for_session(
            session,
            &[json!("subscribe"), json!(root), json!("sub"), query],
            "/tmp/sock",
        )
        .envelopes();
    assert_eq!(response.len(), 2);

    session
        .subscriptions()
        .subscriptions
        .get("sub")
        .expect("original subscription should exist")
        .clone()
}

fn assert_subscription_preserved(session: &ClientSession, original: &SubscriptionEntry) {
    let current = session
        .subscriptions()
        .subscriptions
        .get("sub")
        .expect("duplicate subscribe must preserve original subscription");
    assert_eq!(session.subscriptions().subscriptions.len(), 1);
    assert_eq!(current, original);
}
