/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(test)]
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use tempfile::TempDir;
use watchman::protocol::ProtocolState;
use watchman::subscription::SessionHandle;
use watchman::watcher::{FileChange, FileChangeKind, WatcherOutcome};

mod common;

#[test]
fn drop_policy_discards_changes_made_while_the_state_is_asserted() {
    let dir = common::tempdir();
    let root = common::subdir(&dir, "root");
    let mut state = ProtocolState::default();
    let session = SessionHandle::new();
    send(&mut state, &session, &json!(["watch", root]));
    send(
        &mut state,
        &session,
        &json!(["subscribe", root, "sub_drop", {"fields": ["name"], "drop": ["busy"]}]),
    );
    // Live delivery would otherwise consume the change before the flush.
    send(
        &mut state,
        &session,
        &json!(["debug-set-subscriptions-paused", {"sub_drop": true}]),
    );
    send(
        &mut state,
        &session,
        &json!(["state-enter", root, {"name": "busy"}]),
    );

    create_file(&mut state, &root, "dropped.txt");
    let flush = json!(["flush-subscriptions", root, {"sync_timeout": 0}]);
    let while_busy = send(&mut state, &session, &flush);
    assert_eq!(
        while_busy.len(),
        1,
        "no delivery while busy: {while_busy:?}"
    );
    assert_eq!(while_busy[0]["dropped"], json!(["sub_drop"]));

    send(
        &mut state,
        &session,
        &json!(["state-leave", root, {"name": "busy"}]),
    );
    create_file(&mut state, &root, "kept.txt");
    let after_leave = send(&mut state, &session, &flush);
    assert_eq!(after_leave[0]["files"], json!(["kept.txt"]));
    // Dropping fast-forwarded the subscription past the discarded change.
    assert_eq!(after_leave[0]["since"], while_busy[0]["clock"]);
}

#[test]
fn flush_subscriptions_bypasses_defer_and_reports_dropped() {
    let dir = common::tempdir();
    let root = common::subdir(&dir, "flush-subscriptions");
    let mut state = ProtocolState::default();
    let session = SessionHandle::new();
    send(&mut state, &session, &json!(["watch", root]));
    let subscribe = send(
        &mut state,
        &session,
        &json!(["subscribe", root, "sub_flush", {"fields": ["name"], "defer": ["state"]}]),
    );
    let initial_clock = subscribe[1]["clock"].clone();

    send(
        &mut state,
        &session,
        &json!(["state-enter", root, {"name": "state", "metadata": "meta!"}]),
    );
    create_file(&mut state, &root, "changed.txt");

    let flushed = send(
        &mut state,
        &session,
        &json!(["flush-subscriptions", root, {"sync_timeout": 0}]),
    );
    assert_eq!(flushed.len(), 2);
    assert_eq!(flushed[0]["subscription"], "sub_flush");
    assert_eq!(flushed[0]["files"], json!(["changed.txt"]));
    assert_eq!(flushed[0]["since"], initial_clock);
    assert_eq!(flushed[1]["synced"], json!(["sub_flush"]));
    assert_eq!(flushed[1]["no_sync_needed"], json!([]));
    assert_eq!(flushed[1]["dropped"], json!([]));
}

#[test]
fn subscription_delivery_uses_query_freshness_for_initial_and_empty_recrawl_batches() {
    let dir = common::tempdir();
    let root = common::subdir(&dir, "fresh-recrawl");
    std::fs::write(
        root.join(".watchmanconfig"),
        br#"{"suppress_recrawl_warnings":true}"#,
    )
    .unwrap();
    std::fs::write(root.join("tracked.txt"), b"before").unwrap();

    let mut state = ProtocolState::default();
    let session = SessionHandle::new();
    send(&mut state, &session, &json!(["watch", root]));
    std::fs::write(root.join("tracked.txt"), b"after").unwrap();
    apply(
        &mut state,
        &root,
        [(root.join("tracked.txt"), FileChangeKind::Modify)],
    );

    let initial = send(
        &mut state,
        &session,
        &json!(["subscribe", root, "fresh_sub", {
            "fields": ["name"],
            "since": "c:0:0:0:999",
            "expression": ["name", "tracked.txt"],
        }]),
    );
    assert_eq!(initial[1]["is_fresh_instance"], json!(true));
    assert_eq!(initial[1]["files"], json!(["tracked.txt"]));

    std::fs::remove_file(root.join("tracked.txt")).unwrap();
    send(&mut state, &session, &json!(["debug-recrawl", root]));
    apply(&mut state, &root, Vec::<(PathBuf, FileChangeKind)>::new());

    let deliveries = state.take_unilateral(&session).unwrap();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0]["is_fresh_instance"], json!(true));
    assert!(deliveries[0].get("files").is_none());
    assert!(deliveries[0].get("warning").is_none());
}

#[test]
fn state_enter_leave_and_asserted_states_are_exposed() {
    let dir = common::tempdir();
    let root = common::subdir(&dir, "asserted-states");
    let mut state = ProtocolState::default();
    let session = SessionHandle::new();
    send(&mut state, &session, &json!(["watch", root]));
    send(
        &mut state,
        &session,
        &json!(["state-enter", root, {"name": "busy"}]),
    );
    let subscribe = send(
        &mut state,
        &session,
        &json!(["subscribe", root, "sub_states", {"fields": ["name"]}]),
    );
    assert_eq!(subscribe[0]["asserted-states"], json!(["busy"]));

    let other_root = common::subdir(&dir, "asserted-states-other");
    send(&mut state, &session, &json!(["watch", other_root]));
    let other_subscribe = send(
        &mut state,
        &session,
        &json!(["subscribe", other_root, "sub_states_other", {"fields": ["name"]}]),
    );
    assert_eq!(other_subscribe[0]["asserted-states"], json!([]));

    let asserted_states = send(
        &mut state,
        &session,
        &json!(["debug-get-asserted-states", root]),
    );
    assert_eq!(
        asserted_states[0]["states"],
        json!([{"name": "busy", "state": "Asserted"}])
    );

    let defer_root = common::subdir(&dir, "asserted-states-defer");
    send(&mut state, &session, &json!(["watch", defer_root]));
    send(
        &mut state,
        &session,
        &json!(["subscribe", defer_root, "sub_defer", {"fields": ["name"], "defer": ["busy"]}]),
    );
    let entered = send(
        &mut state,
        &session,
        &json!(["state-enter", defer_root, {"name": "busy", "metadata": "enter-meta"}]),
    );
    assert_eq!(entered[0]["state-enter"], json!("busy"));
    assert_eq!(entered[1]["subscription"], json!("sub_defer"));
    assert_eq!(entered[1]["state-enter"], json!("busy"));
    assert_eq!(entered[1]["metadata"], json!("enter-meta"));

    let left = send(
        &mut state,
        &session,
        &json!(["state-leave", root, {"name": "busy"}]),
    );
    assert_eq!(left[0]["state-leave"], json!("busy"));

    let defer_left = send(
        &mut state,
        &session,
        &json!(["state-leave", defer_root, {"name": "busy", "metadata": "leave-meta"}]),
    );
    assert_eq!(defer_left[0]["state-leave"], json!("busy"));
    assert_eq!(defer_left[1]["subscription"], json!("sub_defer"));
    assert_eq!(defer_left[1]["state-leave"], json!("busy"));
    assert_eq!(defer_left[1]["metadata"], json!("leave-meta"));
}

#[test]
fn state_enter_leave_accept_a_bare_string_name() {
    let dir = common::tempdir();
    let root = common::subdir(&dir, "asserted-states-string");
    let mut state = ProtocolState::default();
    let session = SessionHandle::new();
    send(&mut state, &session, &json!(["watch", root]));
    send(
        &mut state,
        &session,
        &json!(["subscribe", root, "sub_defer_string", {"fields": ["name"], "defer": ["busy"]}]),
    );

    let entered = send(&mut state, &session, &json!(["state-enter", root, "busy"]));
    assert_eq!(entered[0]["state-enter"], json!("busy"));
    assert_eq!(entered[1]["subscription"], json!("sub_defer_string"));
    assert_eq!(entered[1]["state-enter"], json!("busy"));

    let left = send(&mut state, &session, &json!(["state-leave", root, "busy"]));
    assert_eq!(left[0]["state-leave"], json!("busy"));
    assert_eq!(left[1]["subscription"], json!("sub_defer_string"));
    assert_eq!(left[1]["state-leave"], json!("busy"));
}

#[test]
fn duplicate_subscribe_warns_and_replaces_the_query_with_initial_results() {
    let dir = common::tempdir();
    let root = configured_temp_root(
        &dir,
        "duplicate-warning-default",
        br#"{"enforce_unique_subscription_names":false}
"#,
    );
    let mut state = ProtocolState::default();
    let session = SessionHandle::new();
    std::fs::write(root.join("lemon"), b"original").unwrap();
    std::fs::write(root.join("banana"), b"replacement").unwrap();

    send(&mut state, &session, &json!(["watch-project", root]));
    subscribe_named_sub(&mut state, &session, &root, "lemon");
    let duplicate = send(
        &mut state,
        &session,
        &json!(["subscribe", root, "sub", {"fields": ["name"], "expression": ["name", "banana"]}]),
    );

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

    // Only the replacement query is live.
    assert_eq!(
        delivered_after_changing(&mut state, &session, &root, &["lemon", "banana"]),
        ["banana"]
    );

    let unsubscribe = |state: &mut ProtocolState| {
        send(state, &session, &json!(["unsubscribe", root, "sub"]))[0]["deleted"].clone()
    };
    assert_eq!(unsubscribe(&mut state), json!(true));
    assert_eq!(
        unsubscribe(&mut state),
        json!(false),
        "replacing a subscription by name must leave nothing behind"
    );
}

#[test]
fn invalid_subscribe_is_rejected_before_registration_and_same_name_can_retry() {
    let dir = common::tempdir();
    let root = common::subdir(&dir, "invalid-retry");
    std::fs::write(root.join("tracked.txt"), b"tracked").unwrap();
    let mut state = ProtocolState::default();
    let session = SessionHandle::new();
    send(&mut state, &session, &json!(["watch", root]));
    let is_subscribed = |state: &mut ProtocolState, name: &str| {
        send(state, &session, &json!(["unsubscribe", root, name]))[0]["deleted"] == json!(true)
    };

    let invalid = send(
        &mut state,
        &session,
        &json!(["subscribe", root, "retry", {"fields": ["name"], "expression": ["unknown"]}]),
    );
    assert_eq!(invalid.len(), 1);
    assert!(
        invalid[0]["error"]
            .as_str()
            .is_some_and(|error| error.starts_with("failed to parse query:"))
    );
    assert!(invalid[0].get("subscribe").is_none());
    assert!(invalid[0].get("unilateral").is_none());
    assert!(!is_subscribed(&mut state, "retry"));
    assert_eq!(state.take_unilateral(&session).unwrap(), [] as [Value; 0]);

    let valid = send(
        &mut state,
        &session,
        &json!(["subscribe", root, "retry", {"fields": ["name"], "expression": ["name", "tracked.txt"]}]),
    );
    assert_eq!(valid.len(), 2);
    assert_eq!(valid[0]["subscribe"], json!("retry"));
    assert_eq!(valid[1]["subscription"], json!("retry"));
    assert_eq!(valid[1]["is_fresh_instance"], json!(true));
    assert!(is_subscribed(&mut state, "retry"));

    let invalid_option = send(
        &mut state,
        &session,
        &json!(["subscribe", root, "invalid-option", {"fields": ["name"], "defer": "not-an-array"}]),
    );
    assert_eq!(invalid_option.len(), 1);
    assert_eq!(
        invalid_option[0]["error"],
        json!("failed to parse query: defer field must be an array of strings")
    );
    assert!(!is_subscribed(&mut state, "invalid-option"));

    let invalid_name = send(
        &mut state,
        &session,
        &json!(["subscribe", root, 42, {"fields": ["name"]}]),
    );
    assert_eq!(invalid_name.len(), 1);
    assert_eq!(
        invalid_name[0]["error"],
        json!("expected 2nd parameter to be subscription name")
    );
}

/// Wire texts: the first two are upstream Watchman's wording, the last is the
/// config loader's diagnostic for a mistyped value.
#[test]
fn duplicate_subscribe_that_cannot_replace_returns_an_error_and_keeps_the_original() {
    let cases = [
        (
            "enforced",
            br#"{"enforce_unique_subscription_names":true}"#.as_slice(),
            "subscription name 'sub' is not unique",
        ),
        (
            "wrong-type",
            br#"{"enforce_unique_subscription_names":"yes"}"#.as_slice(),
            "failed to load config: Expected config value enforce_unique_subscription_names to be a boolean",
        ),
    ];
    for (name, config, expected_error) in cases {
        let dir = common::tempdir();
        let root = configured_temp_root(&dir, name, config);
        let mut state = ProtocolState::default();
        let session = SessionHandle::new();
        send(&mut state, &session, &json!(["watch-project", root]));
        subscribe_named_sub(&mut state, &session, &root, "lemon");

        let duplicate = send(
            &mut state,
            &session,
            &json!(["subscribe", root, "sub", {"fields": ["name"], "expression": ["name", "banana"]}]),
        );

        assert_eq!(duplicate.len(), 1, "{name}");
        assert_eq!(duplicate[0]["version"], json!(watchman::PROTOCOL_VERSION));
        assert_eq!(duplicate[0]["error"], json!(expected_error), "{name}");
        assert!(duplicate[0].get("subscribe").is_none(), "{name}");
        assert!(duplicate[0].get("warning").is_none(), "{name}");
        assert!(duplicate[0].get("unilateral").is_none(), "{name}");

        // The original query is still the live one.
        assert_eq!(
            delivered_after_changing(&mut state, &session, &root, &["lemon", "banana"]),
            ["lemon"],
            "{name}"
        );
    }
}

#[test]
fn flush_validates_sync_timeout_and_subscription_selection() {
    let dir = common::tempdir();
    let root = common::subdir(&dir, "flush-validate");
    let mut state = ProtocolState::default();
    let session = SessionHandle::new();
    send(&mut state, &session, &json!(["watch", root]));
    send(
        &mut state,
        &session,
        &json!(["subscribe", root, "sub_validate", {"fields": ["name"]}]),
    );

    let cases = [
        (json!({"sync_timeout": "bad"}), "must be an integer"),
        (
            json!({"sync_timeout": -1}),
            "must be a non-negative integer",
        ),
        (json!({"sync_timeout": u64::MAX}), "must be <="),
        (
            json!({"subscriptions": ["missing"], "sync_timeout": 0}),
            "this client does not have a subscription named",
        ),
        // The options argument must itself be an object.
        (json!("bad-third-arg"), "'sync_timeout' must be an integer"),
    ];
    for (options, expected) in cases {
        let response = send(
            &mut state,
            &session,
            &json!(["flush-subscriptions", root, options]),
        );
        assert!(
            response[0]["error"]
                .as_str()
                .is_some_and(|error| error.contains(expected)),
            "{options}: expected an error containing {expected:?}, got {response:?}"
        );
    }
}

#[test]
fn flush_subscriptions_cross_root_error_matches_upstream() {
    let dir = common::tempdir();
    let first_root = common::subdir(&dir, "first-root");
    let second_root = common::subdir(&dir, "second-root");
    let mut state = ProtocolState::default();
    let session = SessionHandle::new();
    send(&mut state, &session, &json!(["watch", first_root]));
    send(&mut state, &session, &json!(["watch", second_root]));
    send(
        &mut state,
        &session,
        &json!(["subscribe", second_root, "sub_other_root", {"fields": ["name"]}]),
    );

    let response = send(
        &mut state,
        &session,
        &json!(["flush-subscriptions", first_root, {"subscriptions": ["sub_other_root"], "sync_timeout": 0}]),
    );
    assert_eq!(
        response[0]["error"],
        json!(format!(
            "subscription 'sub_other_root' is on root '{}' different from command root '{}'",
            second_root.display(),
            first_root.display()
        ))
    );
}

#[test]
fn flush_delivers_the_other_subscriptions_when_one_cannot_be_evaluated() {
    let dir = common::tempdir();
    let root = common::subdir(&dir, "flush-one-fails");
    std::fs::create_dir(root.join("sub")).unwrap();
    let mut state = ProtocolState::default();
    let session = SessionHandle::new();
    send(&mut state, &session, &json!(["watch", root]));
    send(
        &mut state,
        &session,
        &json!(["subscribe", root, "a_ok", {"fields": ["name"]}]),
    );
    send(
        &mut state,
        &session,
        &json!(["subscribe", root, "z_broken", {
            "fields": ["name"], "glob": ["*"], "relative_root": "sub",
        }]),
    );
    send(
        &mut state,
        &session,
        &json!(["debug-set-subscriptions-paused", {"a_ok": true, "z_broken": true}]),
    );
    std::fs::remove_dir(root.join("sub")).unwrap();
    create_file(&mut state, &root, "changed.txt");

    let flushed = send(
        &mut state,
        &session,
        &json!(["flush-subscriptions", root, {"sync_timeout": 0}]),
    );
    assert_eq!(flushed.len(), 2, "{flushed:?}");
    assert_eq!(flushed[0]["subscription"], "a_ok");
    assert_eq!(flushed[0]["files"], json!(["changed.txt"]));
    assert_eq!(flushed[1]["synced"], json!(["a_ok"]));
    assert_eq!(flushed[1]["no_sync_needed"], json!(["z_broken"]));
}

#[test]
fn state_leave_drops_what_its_own_sync_observed_for_other_sessions() {
    let dir = common::tempdir();
    let root = common::subdir(&dir, "leave-sync-order");
    let mut state = ProtocolState::default();
    let writer = SessionHandle::new();
    let listener = SessionHandle::new();
    send(&mut state, &writer, &json!(["watch", root]));
    send(
        &mut state,
        &listener,
        &json!(["subscribe", root, "sub_drop", {"fields": ["name"], "drop": ["busy"]}]),
    );
    send(
        &mut state,
        &listener,
        &json!(["debug-set-subscriptions-paused", {"sub_drop": true}]),
    );
    send(
        &mut state,
        &writer,
        &json!(["state-enter", root, {"name": "busy"}]),
    );

    std::fs::write(root.join("written.txt"), b"x").unwrap();
    send(
        &mut state,
        &writer,
        &json!(["state-leave", root, {"name": "busy", "sync_timeout": 5000}]),
    );

    let flushed = send(
        &mut state,
        &listener,
        &json!(["flush-subscriptions", root, {"sync_timeout": 0}]),
    );
    assert_eq!(
        flushed.len(),
        1,
        "the change was made while busy: {flushed:?}"
    );
}

#[test]
fn an_unannounced_state_enter_leaves_other_sessions_subscriptions_alone() {
    let dir = common::tempdir();
    let root = common::subdir(&dir, "unannounced-enter");
    let mut state = ProtocolState::default();
    let writer = SessionHandle::new();
    let listener = SessionHandle::new();
    send(&mut state, &writer, &json!(["watch", root]));
    send(
        &mut state,
        &listener,
        &json!(["subscribe", root, "sub_defer", {"fields": ["name"], "defer": ["busy"]}]),
    );
    let entered = send(
        &mut state,
        &writer,
        &json!(["state-enter", root, {"name": "busy", "sync_timeout": "soon"}]),
    );
    assert_eq!(entered[0]["state-leave"], "busy");

    create_file(&mut state, &root, "changed.txt");
    state.poll_runtime_activity();
    let delivered = state.take_unilateral(&listener).unwrap();
    assert!(
        delivered
            .iter()
            .any(|pdu| pdu["files"] == json!(["changed.txt"])),
        "{delivered:?}"
    );
    assert!(delivered.iter().all(|pdu| pdu.get("state-enter").is_none()));
}

/// A cookie synchronization that a client's request waits on drains the
/// watcher; other sessions' subscriptions must still hear what it observed.
#[test]
fn a_change_first_observed_by_a_client_sync_wakes_other_sessions_subscriptions() {
    let dir = common::tempdir();
    let root = common::subdir(&dir, "sync-wakes-subscribers");
    let mut state = ProtocolState::default();
    let listener = SessionHandle::new();
    let writer = SessionHandle::new();
    send(&mut state, &listener, &json!(["watch", root]));
    send(
        &mut state,
        &listener,
        &json!(["subscribe", root, "sub", {"fields": ["name"]}]),
    );
    let _ = state.take_unilateral(&listener).unwrap();

    std::fs::write(root.join("synced.txt"), b"x").unwrap();
    let clock = send(
        &mut state,
        &writer,
        &json!(["clock", root, {"sync_timeout": 5000}]),
    );
    assert!(clock[0].get("error").is_none(), "{clock:?}");

    common::wait_until("the subscription to deliver the synced change", || {
        state.poll_runtime_activity();
        state
            .take_unilateral(&listener)
            .unwrap()
            .iter()
            .any(|pdu| pdu["files"] == json!(["synced.txt"]))
    });
}

fn configured_temp_root(dir: &TempDir, name: &str, config: &[u8]) -> PathBuf {
    let root = common::subdir(dir, name);
    std::fs::write(root.join(".watchmanconfig"), config).unwrap();
    root
}

fn send(state: &mut ProtocolState, session: &SessionHandle, request: &Value) -> Vec<Value> {
    state.handle_request_for_session(session, request.as_array().unwrap())
}

fn apply<P: AsRef<Path>>(
    state: &mut ProtocolState,
    root: &Path,
    changes: impl IntoIterator<Item = (P, FileChangeKind)>,
) {
    let changes = changes
        .into_iter()
        .map(|(path, kind)| FileChange {
            path: path.as_ref().to_path_buf(),
            kind,
        })
        .collect();
    assert!(state.apply_watcher_outcome(root, WatcherOutcome::ApplyEvents(changes)));
}

fn create_file(state: &mut ProtocolState, root: &Path, name: &str) {
    std::fs::write(root.join(name), b"x").unwrap();
    apply(state, root, [(root.join(name), FileChangeKind::Create)]);
}

/// Subscribes `sub` to the file named `file`.
fn subscribe_named_sub(
    state: &mut ProtocolState,
    session: &SessionHandle,
    root: &Path,
    file: &str,
) {
    let response = send(
        state,
        session,
        &json!(["subscribe", root, "sub", {"fields": ["name"], "expression": ["name", file]}]),
    );
    assert_eq!(response.len(), 2, "{response:?}");
}

/// Modifies each named file in turn and returns the distinct file names the
/// session's subscriptions then deliver.
fn delivered_after_changing(
    state: &mut ProtocolState,
    session: &SessionHandle,
    root: &Path,
    names: &[&str],
) -> Vec<String> {
    state.take_unilateral(session).unwrap();
    for name in names {
        std::fs::write(root.join(name), b"changed").unwrap();
        apply(state, root, [(root.join(name), FileChangeKind::Modify)]);
    }
    state.poll_runtime_activity();
    state
        .take_unilateral(session)
        .unwrap()
        .iter()
        .flat_map(|delivery| delivery["files"].as_array().cloned().unwrap_or_default())
        .filter_map(|name| name.as_str().map(str::to_owned))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}
