/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use serde_json::json;
use watchman::protocol::ProtocolState;
use watchman::session::ClientSession;
use watchman::subscription::SubscriptionAction;

#[test]
fn drop_action_fast_forwards_since_and_suppresses_delivery() {
    let root = temp_root("drop");
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    let _ = state.handle_request(
        &[
            json!("subscribe"),
            json!(root),
            json!("sub_drop"),
            json!({"fields": ["name"], "drop": ["defer_vcs"]}),
        ],
        "/tmp/sock",
    );

    state.apply_subscription_action_for_test("sub_drop", SubscriptionAction::Drop, "c:1:5");
    assert_eq!(
        state.subscription_since_for_test("sub_drop").as_deref(),
        Some("c:1:5")
    );
}

#[test]
fn flush_subscriptions_bypasses_defer_and_reports_dropped() {
    let root = temp_root("flush-subscriptions");
    let mut state = ProtocolState::default();
    let _ = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    let _ = state.handle_request(
        &[
            json!("subscribe"),
            json!(root),
            json!("sub_flush"),
            json!({"fields": ["name"], "defer": ["state"]}),
        ],
        "/tmp/sock",
    );

    state.apply_subscription_action_for_test("sub_flush", SubscriptionAction::Drop, "c:1:9");
    let flushed = state.handle_request(
        &[json!("flush-subscriptions"), json!(root.clone())],
        "/tmp/sock",
    );
    let dropped = flushed[0]["dropped"].as_array().unwrap();
    assert!(dropped.iter().any(|v| v == "sub_flush"));
}

#[test]
fn state_enter_leave_and_asserted_states_are_exposed() {
    let root = temp_root("asserted-states");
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
    assert!(asserted.is_empty());

    let other_root = temp_root("asserted-states-other");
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
    assert!(other_asserted.is_empty());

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
            &[json!("state-leave"), json!(root), json!({"name":"busy"})],
            "/tmp/sock",
        )
        .envelopes();
    assert_eq!(left[0]["state-leave"], json!("busy"));
}

#[test]
fn duplicate_and_unsubscribe_cleanup_do_not_leave_zombies() {
    let root = temp_root("dup");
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
fn flush_validates_sync_timeout_and_subscription_selection() {
    let root = temp_root("flush-validate");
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
            json!({"subscriptions": ["missing"]}),
        ],
        "/tmp/sock",
    );
    assert!(
        unknown_subscription[0]["error"]
            .as_str()
            .unwrap()
            .contains("does not exist")
    );
}

fn temp_root(name: &str) -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!(
        "watchman-server-subscription-semantics-{}-{}",
        std::process::id(),
        name
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}
