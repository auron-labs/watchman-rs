/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use serde_json::json;
use std::fs;
use std::time::Duration;

mod common;

use watchman::protocol::ProtocolState;
use watchman::session::ClientSession;
use watchman::signals;

#[test]
fn shutdown_server_sets_stop_state() {
    let _guard = protocol_surface_test_lock();
    signals::reset_stop_state_for_test();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[json!("shutdown-server")], "/tmp/sock");
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0]["shutdown-server"], true);
    assert!(signals::should_stop());
    signals::reset_stop_state_for_test();
}

#[test]
fn list_capabilities_includes_shutdown_server() {
    let _guard = protocol_surface_test_lock();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[json!("list-capabilities")], "/tmp/sock");
    assert_eq!(responses.len(), 1);
    let caps = responses[0]["capabilities"].as_array().unwrap();
    assert!(caps.iter().any(|value| value == "cmd-shutdown-server"));

    let version = state.handle_request(
        &[
            json!("version"),
            json!({
                "required": ["cmd-shutdown-server"]
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(version[0]["capabilities"]["cmd-shutdown-server"], true);
}

#[test]
fn json_get_sockname_surface() {
    let _guard = protocol_surface_test_lock();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[json!("get-sockname")], "/tmp/sock");
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0]["sockname"], "/tmp/sock");
}

#[test]
fn unknown_command_surface() {
    let _guard = protocol_surface_test_lock();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[json!("unknown-command")], "/tmp/sock");
    assert_eq!(responses.len(), 1);
    let err = responses[0]["error"].as_str().unwrap();
    assert!(err.contains("unknown command unknown-command"));
}

#[test]
fn unwatched_root_errors_suggest_watch_project_and_root_markers() {
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("watchman-unwatched-root-surface");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();

    let mut state = ProtocolState::default();
    let responses = state.handle_request(
        &[json!("query"), json!(root), json!({"fields": ["name"]})],
        "/tmp/sock",
    );

    let err = responses[0]["error"].as_str().unwrap();
    assert!(err.contains(root.to_string_lossy().as_ref()));
    assert!(err.contains("watch-project"));
    assert!(err.contains(".watchmanconfig"));
}

#[test]
fn subscribe_initial_and_unilateral_surface() {
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("watchman-subscribe-surface");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();

    let mut state = ProtocolState::default();
    let mut session = ClientSession::default();
    let _ = state
        .handle_request_for_session(&mut session, &[json!("watch"), json!(root)], "/tmp/sock")
        .envelopes();
    let responses = state
        .handle_request_for_session(
            &mut session,
            &[
                json!("subscribe"),
                json!(root),
                json!("my_sub"),
                json!({"fields": ["name"]}),
            ],
            "/tmp/sock",
        )
        .envelopes();
    assert_eq!(responses.len(), 2);
    assert_eq!(responses[0]["subscribe"], "my_sub");
    assert_eq!(responses[1]["subscription"], "my_sub");
    assert_eq!(responses[1]["unilateral"], true);

    let duplicate = state
        .handle_request_for_session(
            &mut session,
            &[
                json!("subscribe"),
                json!(root),
                json!("my_sub"),
                json!({"fields": ["name"]}),
            ],
            "/tmp/sock",
        )
        .envelopes();
    assert_eq!(duplicate.len(), 1);
    assert_eq!(
        duplicate[0]["warning"],
        "subscription name 'my_sub' is not unique"
    );
}

#[test]
fn version_with_capability_negotiation_surface() {
    let _guard = protocol_surface_test_lock();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(
        &[
            json!("version"),
            json!({
                "optional": ["cmd-get-pid"],
                "required": ["cmd-unknown-capability"]
            }),
        ],
        "/tmp/sock",
    );

    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0]["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(
        responses[0]["buildinfo"],
        option_env!("WATCHMAN_BUILDINFO").unwrap_or(env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(responses[0]["capabilities"]["cmd-get-pid"], true);
    assert_eq!(
        responses[0]["capabilities"]["cmd-unknown-capability"],
        false
    );
    let err = responses[0]["error"].as_str().unwrap();
    assert!(err.contains("client required capabilities ["));
}

#[test]
fn list_capabilities_phase2_slice() {
    let _guard = protocol_surface_test_lock();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[json!("list-capabilities")], "/tmp/sock");
    assert_eq!(responses.len(), 1);
    let caps = responses[0]["capabilities"].as_array().unwrap();
    let expected = vec![
        "bser-v2",
        "cmd-clock",
        "cmd-debug-ageout",
        "cmd-debug-contenthash",
        "cmd-debug-drop-privs",
        "cmd-debug-get-asserted-states",
        "cmd-debug-get-subscriptions",
        "cmd-debug-poison",
        "cmd-debug-recrawl",
        "cmd-debug-root-status",
        "cmd-debug-set-parallel-crawl",
        "cmd-debug-set-subscriptions-paused",
        "cmd-debug-show-cursors",
        "cmd-debug-status",
        "cmd-debug-symlink-target-cache",
        "cmd-debug-watcher-info",
        "cmd-debug-watcher-info-clear",
        "cmd-find",
        "cmd-flush-subscriptions",
        "cmd-get-config",
        "cmd-get-log",
        "cmd-get-pid",
        "cmd-get-sockname",
        "cmd-list-capabilities",
        "cmd-log",
        "cmd-log-level",
        "cmd-shutdown-server",
        "cmd-query",
        "cmd-since",
        "cmd-state-enter",
        "cmd-state-leave",
        "cmd-subscribe",
        "cmd-trigger",
        "cmd-trigger-del",
        "cmd-trigger-list",
        "cmd-unsubscribe",
        "cmd-version",
        "cmd-watch",
        "cmd-watch-del",
        "cmd-watch-del-all",
        "cmd-watch-list",
        "cmd-watch-project",
        "saved-state-local",
        "scm-git",
        "scm-hg",
        "scm-since",
    ];
    assert_eq!(caps.len(), expected.len());
    for cap in expected {
        assert!(caps.iter().any(|v| v == cap));
    }
}

#[test]
fn list_capabilities_exposes_phase10_commands_without_global_log_level() {
    let _guard = protocol_surface_test_lock();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[json!("list-capabilities")], "/tmp/sock");
    let caps = responses[0]["capabilities"].as_array().unwrap();

    for capability in [
        "cmd-find",
        "cmd-get-config",
        "cmd-get-log",
        "cmd-log",
        "cmd-log-level",
    ] {
        assert!(caps.iter().any(|value| value == capability));
    }
    assert!(!caps.iter().any(|value| value == "cmd-global-log-level"));
}

#[test]
fn find_wraps_query_engine_for_default_and_pattern_queries() {
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("watchman-find-surface");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    std::fs::write(root.join("foo.c"), b"int main() {}\n").unwrap();
    std::fs::write(root.join("bar.txt"), b"hello\n").unwrap();

    let mut state = ProtocolState::default();
    let watch = state.handle_request(&[json!("watch-project"), json!(root)], "/tmp/sock");
    assert_eq!(watch.len(), 1);

    let find_all = state.handle_request(&[json!("find"), json!(root)], "/tmp/sock");
    let all_files = find_all[0]["files"].as_array().unwrap();
    assert!(all_files.iter().any(|entry| entry["name"] == "foo.c"));
    assert!(all_files.iter().any(|entry| entry["name"] == "bar.txt"));
    assert!(find_all[0]["clock"].as_str().is_some());

    let find_pcre = state.handle_request(
        &[json!("find"), json!(root), json!("-p"), json!(".*\\.txt$")],
        "/tmp/sock",
    );
    let pcre_files = find_pcre[0]["files"].as_array().unwrap();
    assert_eq!(pcre_files.len(), 1);
    assert_eq!(pcre_files[0]["name"], "bar.txt");
}

#[test]
fn get_config_returns_only_local_watchmanconfig_or_empty_object() {
    let _guard = protocol_surface_test_lock();
    let empty_root = unique_temp_root("watchman-get-config-empty");
    let _ = std::fs::remove_dir_all(&empty_root);
    std::fs::create_dir_all(&empty_root).unwrap();

    let configured_root = unique_temp_root("watchman-get-config-local");
    let _ = std::fs::remove_dir_all(&configured_root);
    std::fs::create_dir_all(&configured_root).unwrap();
    std::fs::write(
        configured_root.join(".watchmanconfig"),
        br#"{"test-key":"test-value","ignore_dirs":["buck-out"]}"#,
    )
    .unwrap();

    let mut state = ProtocolState::default();
    state.handle_request(&[json!("watch-project"), json!(empty_root)], "/tmp/sock");
    state.handle_request(
        &[json!("watch-project"), json!(configured_root)],
        "/tmp/sock",
    );

    let empty = state.handle_request(&[json!("get-config"), json!(empty_root)], "/tmp/sock");
    assert_eq!(empty[0]["config"], json!({}));

    let local = state.handle_request(&[json!("get-config"), json!(configured_root)], "/tmp/sock");
    assert_eq!(
        local[0]["config"],
        json!({"test-key":"test-value","ignore_dirs":["buck-out"]})
    );
}

#[test]
fn log_commands_validate_and_write_to_the_configured_logfile() {
    let _guard = protocol_surface_test_lock();
    watchman::logging::reset_for_test();
    let log_path = unique_temp_root("watchman-log-surface");
    watchman::logging::initialize(Some(&log_path)).unwrap();

    let mut state = ProtocolState::default();

    let wrong_arity = state.handle_request(&[json!("log-level")], "/tmp/sock");
    assert!(
        wrong_arity[0]["error"]
            .as_str()
            .unwrap()
            .contains("wrong number of arguments")
    );

    let invalid_level = state.handle_request(&[json!("log-level"), json!("invalid")], "/tmp/sock");
    assert!(
        invalid_level[0]["error"]
            .as_str()
            .unwrap()
            .contains("invalid log level")
    );

    let set_level = state.handle_request(&[json!("log-level"), json!("debug")], "/tmp/sock");
    assert_eq!(set_level[0]["log_level"], "debug");

    let get_log = state.handle_request(&[json!("get-log")], "/tmp/sock");
    assert_eq!(get_log[0]["log"], json!(log_path.display().to_string()));

    let logged = state.handle_request(
        &[json!("log"), json!("debug"), json!("phase10 test line")],
        "/tmp/sock",
    );
    assert_eq!(logged[0]["logged"], true);
    let contents = std::fs::read_to_string(&log_path).unwrap();
    assert!(contents.contains("phase10 test line"));
}

#[test]
fn poll_runtime_activity_runs_age_out_on_configured_cadence() {
    let _guard = protocol_surface_test_lock();
    let root = std::env::temp_dir().join(format!(
        "watchman-protocol-age-out-surface-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join(".watchmanconfig"),
        br#"{"gc_age_seconds":0,"gc_interval_seconds":1}"#,
    )
    .unwrap();

    let deleted = root.join("deleted.txt");
    std::fs::write(&deleted, b"gone soon").unwrap();

    let mut state = ProtocolState::default();
    let watch = state.handle_request(&[json!("watch-project"), json!(root)], "/tmp/sock");
    assert_eq!(watch.len(), 1);

    let root_resolution = state
        .roots_for_test()
        .resolve_existing(&root)
        .unwrap()
        .unwrap();
    let view = root_resolution.root.view();

    view.set_named_cursor("stale", 0);

    std::fs::remove_file(&deleted).unwrap();
    state.apply_watcher_outcome_for_test(
        &root,
        watchman::watcher::WatcherOutcome::ApplyEvents(vec![watchman::watcher::FileChange {
            path: deleted,
            kind: watchman::watcher::FileChangeKind::Delete,
        }]),
    );

    assert!(
        view.snapshot_files()
            .iter()
            .any(|record| record.path == std::path::Path::new("deleted.txt") && !record.exists)
    );
    assert_eq!(view.named_cursor("stale"), Some(0));

    std::thread::sleep(Duration::from_secs(2));
    let errors = state.poll_runtime_activity();
    assert!(errors.is_empty(), "poll errors: {errors:?}");

    assert!(
        !view
            .snapshot_files()
            .iter()
            .any(|record| record.path == std::path::Path::new("deleted.txt"))
    );
    assert_eq!(view.named_cursor("stale"), None);
}

#[test]
fn daemon_session_subscriptions_prevent_idle_reap() {
    let _guard = protocol_surface_test_lock();
    let root = std::env::temp_dir().join(format!(
        "watchman-protocol-daemon-subscriptions-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join(".watchmanconfig"),
        br#"{"idle_reap_age_seconds":1}"#,
    )
    .unwrap();

    let mut state = ProtocolState::default();
    let mut session = ClientSession::default();
    let watch = state.handle_request_for_session(
        &mut session,
        &[json!("watch-project"), json!(root)],
        "/tmp/sock",
    );
    assert_eq!(watch.envelopes().len(), 1);

    let subscribe = state.handle_request_for_session(
        &mut session,
        &[
            json!("subscribe"),
            json!(root),
            json!("daemon_sub"),
            json!({"fields": ["name"]}),
        ],
        "/tmp/sock",
    );
    assert_eq!(subscribe.envelopes().len(), 2);
    state.sync_daemon_session_subscriptions(1, &session);

    std::thread::sleep(Duration::from_secs(2));
    let errors = state.poll_runtime_activity();
    assert!(errors.is_empty(), "poll errors: {errors:?}");

    let root_resolution = state
        .roots_for_test()
        .resolve_existing(&root)
        .unwrap()
        .expect("root should remain watched while subscribed");
    assert!(!root_resolution.root.is_canceled());

    state.clear_daemon_session_subscriptions(1);
    std::thread::sleep(Duration::from_secs(1));
    let errors = state.poll_runtime_activity();
    assert!(errors.is_empty(), "poll errors after cleanup: {errors:?}");
    assert!(
        state
            .roots_for_test()
            .resolve_existing(&root)
            .unwrap()
            .is_none(),
        "root should be reaped after daemon session cleanup"
    );
}

#[test]
fn watch_del_purges_daemon_subscription_tracking_for_rewatched_root() {
    let _guard = protocol_surface_test_lock();
    let root = std::env::temp_dir().join(format!(
        "watchman-protocol-watch-del-cleanup-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join(".watchmanconfig"),
        br#"{"idle_reap_age_seconds":1}"#,
    )
    .unwrap();

    let mut state = ProtocolState::default();
    let mut session = ClientSession::default();
    let _ = state.handle_request_for_session(
        &mut session,
        &[json!("watch-project"), json!(root)],
        "/tmp/sock",
    );
    let _ = state.handle_request_for_session(
        &mut session,
        &[
            json!("subscribe"),
            json!(root),
            json!("daemon_sub"),
            json!({"fields": ["name"]}),
        ],
        "/tmp/sock",
    );
    state.reconcile_daemon_session_subscriptions(1, &mut session);

    let _ = state.handle_request(&[json!("watch-del"), json!(root)], "/tmp/sock");
    let _ = state.handle_request_for_session(&mut session, &[json!("version")], "/tmp/sock");
    state.reconcile_daemon_session_subscriptions(1, &mut session);
    let _ = state.handle_request(&[json!("watch-project"), json!(root)], "/tmp/sock");

    std::thread::sleep(Duration::from_secs(2));
    let errors = state.poll_runtime_activity();
    assert!(errors.is_empty(), "poll errors: {errors:?}");
    assert!(
        state
            .roots_for_test()
            .resolve_existing(&root)
            .unwrap()
            .is_none(),
        "re-watched root should be reaped once watch-del purges stale daemon subscriptions"
    );
}

#[test]
fn poll_runtime_activity_reloads_global_config_after_sighup() {
    let _guard = protocol_surface_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    signals::reset_stop_state_for_test();
    signals::reset_reload_state_for_test();

    let root = unique_temp_root("watchman-sighup-reload-root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

    let config = unique_temp_root("watchman-sighup-reload-config");
    fs::write(&config, b"{\"idle_reap_age_seconds\": 60}\n").unwrap();

    let previous_config = std::env::var_os("WATCHMAN_CONFIG_FILE");
    let previous_home = std::env::var_os("HOME");
    std::env::set_var("WATCHMAN_CONFIG_FILE", &config);
    std::env::remove_var("HOME");
    watchman::config::reload_global_config().unwrap();

    let mut state = ProtocolState::default();
    let watch = state.handle_request(&[json!("watch-project"), json!(root)], "/tmp/sock");
    assert_eq!(watch.len(), 1);

    std::thread::sleep(Duration::from_secs(2));
    let errors = state.poll_runtime_activity();
    assert!(errors.is_empty(), "poll errors before reload: {errors:?}");
    assert!(
        state
            .roots_for_test()
            .resolve_existing(&root)
            .unwrap()
            .is_some(),
        "root should remain watched before reload"
    );

    fs::write(&config, b"{\"idle_reap_age_seconds\": 1}\n").unwrap();
    signals::handle_signal_for_test(libc::SIGHUP);
    assert!(signals::should_reload());
    assert!(!signals::should_stop());

    let errors = state.poll_runtime_activity();
    assert!(errors.is_empty(), "poll errors during reload: {errors:?}");
    assert!(!signals::should_reload());

    std::thread::sleep(Duration::from_secs(2));
    let errors = state.poll_runtime_activity();
    assert!(errors.is_empty(), "poll errors after reload: {errors:?}");
    assert!(
        state
            .roots_for_test()
            .resolve_existing(&root)
            .unwrap()
            .is_none(),
        "root should be reaped after reloading idle_reap_age_seconds"
    );

    if let Some(value) = previous_config {
        std::env::set_var("WATCHMAN_CONFIG_FILE", value);
    } else {
        std::env::remove_var("WATCHMAN_CONFIG_FILE");
    }
    if let Some(value) = previous_home {
        std::env::set_var("HOME", value);
    } else {
        std::env::remove_var("HOME");
    }
    let _ = watchman::config::reload_global_config();
    signals::reset_reload_state_for_test();
    signals::reset_stop_state_for_test();
}

#[test]
fn poll_runtime_activity_preserves_local_idle_reap_override_after_sighup() {
    let _guard = protocol_surface_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    signals::reset_stop_state_for_test();
    signals::reset_reload_state_for_test();

    let root = unique_temp_root("watchman-sighup-local-override-root");
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join(".watchmanconfig"),
        b"{\"idle_reap_age_seconds\":60}\n",
    )
    .unwrap();

    let config = unique_temp_root("watchman-sighup-local-override-config");
    fs::write(&config, b"{\"idle_reap_age_seconds\":60}\n").unwrap();

    let previous_config = std::env::var_os("WATCHMAN_CONFIG_FILE");
    let previous_home = std::env::var_os("HOME");
    std::env::set_var("WATCHMAN_CONFIG_FILE", &config);
    std::env::remove_var("HOME");
    watchman::config::reload_global_config().unwrap();

    let mut state = ProtocolState::default();
    let watch = state.handle_request(&[json!("watch-project"), json!(root)], "/tmp/sock");
    assert_eq!(watch.len(), 1);

    fs::write(&config, b"{\"idle_reap_age_seconds\":1}\n").unwrap();
    signals::handle_signal_for_test(libc::SIGHUP);

    let errors = state.poll_runtime_activity();
    assert!(errors.is_empty(), "poll errors during reload: {errors:?}");

    std::thread::sleep(Duration::from_secs(2));
    let errors = state.poll_runtime_activity();
    assert!(errors.is_empty(), "poll errors after reload: {errors:?}");
    assert!(
        state
            .roots_for_test()
            .resolve_existing(&root)
            .unwrap()
            .is_some(),
        "root-local idle_reap_age_seconds should override reloaded global config"
    );

    if let Some(value) = previous_config {
        std::env::set_var("WATCHMAN_CONFIG_FILE", value);
    } else {
        std::env::remove_var("WATCHMAN_CONFIG_FILE");
    }
    if let Some(value) = previous_home {
        std::env::set_var("HOME", value);
    } else {
        std::env::remove_var("HOME");
    }
    let _ = watchman::config::reload_global_config();
    signals::reset_reload_state_for_test();
    signals::reset_stop_state_for_test();
}

#[test]
fn get_pid_returns_numeric_pid() {
    let _guard = protocol_surface_test_lock();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[json!("get-pid")], "/tmp/sock");
    assert_eq!(responses.len(), 1);
    assert!(responses[0]["pid"].as_u64().is_some());
}

#[test]
fn clock_and_watch_delete_follow_shared_state_model() {
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("watchman-protocol-surface");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

    let mut state = ProtocolState::default();
    let watch = state.handle_request(&[json!("watch-project"), json!(root)], "/tmp/sock");
    assert_eq!(
        watch[0]["watch"],
        json!(std::fs::canonicalize(&root).unwrap())
    );

    let clock = state.handle_request(
        &[json!("clock"), json!(root), json!({"sync_timeout": 0})],
        "/tmp/sock",
    );
    assert!(clock[0]["clock"].as_str().unwrap().starts_with("c:"));

    let deleted = state.handle_request(&[json!("watch-del"), json!(root)], "/tmp/sock");
    assert_eq!(deleted[0]["watch-del"], true);

    let watch_list = state.handle_request(&[json!("watch-list")], "/tmp/sock");
    assert_eq!(watch_list[0]["roots"], json!([]));
}

#[test]
fn watch_project_query_clock_and_watch_list_reflect_live_watcher_mutations() {
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("watchman-protocol-live-surface");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

    let mut state = ProtocolState::default();
    let watch = state.handle_request(&[json!("watch-project"), json!(root)], "/tmp/sock");
    assert_eq!(watch.len(), 1);
    assert_eq!(
        watch[0]["watcher"].as_str().unwrap(),
        expected_watcher_name()
    );

    let created = root.join("live-created.txt");
    std::fs::write(&created, b"first").unwrap();

    wait_until(40, || {
        let queried = state.handle_request(
            &[
                json!("query"),
                json!(root),
                json!({"fields": ["name"], "expression": ["name", "live-created.txt"]}),
            ],
            "/tmp/sock",
        );
        queried[0]
            .get("files")
            .and_then(|files| files.as_array())
            .is_some_and(|files| {
                files.iter().any(|entry| {
                    if let Some(name) = entry.as_str() {
                        return name == "live-created.txt";
                    }
                    entry
                        .get("name")
                        .and_then(|name| name.as_str())
                        .is_some_and(|name| name == "live-created.txt")
                })
            })
    });

    let clock = state.handle_request(
        &[json!("clock"), json!(root), json!({"sync_timeout": 0})],
        "/tmp/sock",
    );
    assert!(clock[0]["clock"].as_str().unwrap().starts_with("c:"));

    let watch_list = state.handle_request(&[json!("watch-list")], "/tmp/sock");
    let roots = watch_list[0]["roots"].as_array().unwrap();
    let canonical = json!(std::fs::canonicalize(&root).unwrap());
    assert!(roots.iter().any(|entry| entry == &canonical));

    std::fs::remove_file(created).unwrap();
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

fn unique_temp_root(prefix: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "{}-{}-{}",
        prefix,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

fn expected_watcher_name() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "fsevents"
    }

    #[cfg(not(target_os = "macos"))]
    {
        "inotify"
    }
}

fn protocol_surface_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|err| err.into_inner())
}

#[test]
fn poll_runtime_activity_reaps_idle_roots_without_triggers_or_subscribers() {
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("watchman-protocol-reap-surface");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join(".watchmanconfig"),
        br#"{"idle_reap_age_seconds":1}"#,
    )
    .unwrap();

    let mut state = ProtocolState::default();
    let watch = state.handle_request(&[json!("watch-project"), json!(root)], "/tmp/sock");
    assert_eq!(watch.len(), 1);

    std::thread::sleep(Duration::from_secs(2));
    let errors = state.poll_runtime_activity();
    assert!(errors.is_empty(), "poll errors: {errors:?}");

    let watch_list = state.handle_request(&[json!("watch-list")], "/tmp/sock");
    assert_eq!(watch_list[0]["roots"], json!([]));
}

#[test]
fn poison_state_blocks_non_lifecycle_requests_with_stable_message() {
    let _guard = protocol_surface_test_lock();
    watchman::poison::set_poison_state(
        "test-path",
        std::time::SystemTime::UNIX_EPOCH,
        "open",
        &std::io::Error::from(std::io::ErrorKind::PermissionDenied),
    );

    let mut state = ProtocolState::default();
    let watch_one =
        state.handle_request(&[json!("watch"), json!(std::env::temp_dir())], "/tmp/sock");
    let watch_two =
        state.handle_request(&[json!("watch"), json!(std::env::temp_dir())], "/tmp/sock");

    let err_one = watch_one[0]["error"].as_str().unwrap();
    let err_two = watch_two[0]["error"].as_str().unwrap();
    assert_eq!(err_one, err_two);
    assert!(err_one.contains("All requests will continue to fail"));

    let pid = state.handle_request(&[json!("get-pid")], "/tmp/sock");
    assert!(pid[0]["pid"].as_u64().is_some());

    watchman::poison::clear_poison_state_for_test();
}

#[test]
fn root_inaccessible_and_warning_surfaces_are_reported_via_status() {
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("watchman-protocol-root-status-surface");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

    let mut state = ProtocolState::default();
    let watch = state.handle_request(&[json!("watch-project"), json!(root)], "/tmp/sock");
    assert_eq!(watch.len(), 1);

    let warning = state.handle_request(
        &[
            json!("debug-root-status"),
            json!(root),
            json!({"simulate_warning": "permission denied"}),
        ],
        "/tmp/sock",
    );
    assert_eq!(warning.len(), 1);
    assert_eq!(warning[0]["warning"], "permission denied");

    let inaccessible = state.handle_request(
        &[
            json!("debug-root-status"),
            json!(root),
            json!({"simulate_failure": "root inaccessible"}),
        ],
        "/tmp/sock",
    );
    assert_eq!(inaccessible[0]["failure_reason"], "root inaccessible");
}

#[test]
fn phase11_debug_commands_report_and_mutate_root_state() {
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("watchman-phase11-debug-root");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    std::fs::write(root.join("file.txt"), b"hello\n").unwrap();

    let mut state = ProtocolState::default();
    state.handle_request(&[json!("watch-project"), json!(root)], "/tmp/sock");

    let status = state.handle_request(&[json!("debug-status")], "/tmp/sock");
    assert_eq!(status.len(), 1);
    assert_eq!(status[0]["roots"].as_array().unwrap().len(), 1);
    assert_eq!(status[0]["clients"].as_array().unwrap().len(), 1);

    let recrawl = state.handle_request(&[json!("debug-recrawl"), json!(root)], "/tmp/sock");
    assert_eq!(recrawl[0]["recrawl"], true);
    let root_status = state.handle_request(&[json!("debug-root-status"), json!(root)], "/tmp/sock");
    assert_eq!(root_status[0]["recrawl_info"]["reason"], "debug-recrawl");
    assert_eq!(root_status[0]["root_status"]["path"], json!(root));

    let ageout = state.handle_request(&[json!("debug-ageout"), json!(root), json!(0)], "/tmp/sock");
    assert_eq!(ageout[0]["ageout"], true);

    let cursors = state.handle_request(&[json!("debug-show-cursors"), json!(root)], "/tmp/sock");
    assert_eq!(cursors[0]["cursors"], json!({}));

    let watcher = state.handle_request(&[json!("debug-watcher-info"), json!(root)], "/tmp/sock");
    assert_eq!(watcher[0]["watcher-debug-info"]["root"], json!(root));
    let clear = state.handle_request(
        &[json!("debug-watcher-info-clear"), json!(root)],
        "/tmp/sock",
    );
    assert_eq!(clear[0]["version"], env!("CARGO_PKG_VERSION"));

    for command in ["debug-contenthash", "debug-symlink-target-cache"] {
        let stats = state.handle_request(&[json!(command), json!(root)], "/tmp/sock");
        assert_eq!(stats[0]["cacheHit"], 0);
        assert_eq!(stats[0]["size"], 0);
    }

    let parallel = state.handle_request(
        &[json!("debug-set-parallel-crawl"), json!(root), json!(false)],
        "/tmp/sock",
    );
    assert_eq!(parallel[0]["enable_parallel_crawl"], false);
}

#[test]
fn phase11_debug_commands_report_session_subscription_state() {
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("watchman-phase11-debug-session");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();

    let mut state = ProtocolState::default();
    let mut session = ClientSession::default();
    state
        .handle_request_for_session(&mut session, &[json!("watch"), json!(root)], "/tmp/sock")
        .envelopes();
    state
        .handle_request_for_session(
            &mut session,
            &[
                json!("subscribe"),
                json!(root),
                json!("sub"),
                json!({"fields": ["name"]}),
            ],
            "/tmp/sock",
        )
        .envelopes();

    let subscriptions = state
        .handle_request_for_session(
            &mut session,
            &[json!("debug-get-subscriptions"), json!(root)],
            "/tmp/sock",
        )
        .envelopes();
    assert_eq!(subscriptions[0]["subscriptions"][0]["name"], "sub");
    assert_eq!(subscriptions[0]["subscriptions"][0]["debug_paused"], false);

    let paused = state
        .handle_request_for_session(
            &mut session,
            &[
                json!("debug-set-subscriptions-paused"),
                json!({"sub": true}),
            ],
            "/tmp/sock",
        )
        .envelopes();
    assert_eq!(
        paused[0]["paused"]["sub"],
        json!({"old": false, "new": true})
    );

    let subscriptions = state
        .handle_request_for_session(
            &mut session,
            &[json!("debug-get-subscriptions"), json!(root)],
            "/tmp/sock",
        )
        .envelopes();
    assert_eq!(subscriptions[0]["subscriptions"][0]["debug_paused"], true);

    state
        .handle_request_for_session(
            &mut session,
            &[json!("state-enter"), json!(root), json!({"name": "busy"})],
            "/tmp/sock",
        )
        .envelopes();
    let states = state
        .handle_request_for_session(
            &mut session,
            &[json!("debug-get-asserted-states"), json!(root)],
            "/tmp/sock",
        )
        .envelopes();
    assert_eq!(states[0]["states"], json!(["busy"]));

    let left = state
        .handle_request_for_session(
            &mut session,
            &[json!("state-leave"), json!(root), json!({"name": "busy"})],
            "/tmp/sock",
        )
        .envelopes();
    assert_eq!(left[0]["state-leave"], json!("busy"));

    let drop_privs = state
        .handle_request_for_session(&mut session, &[json!("debug-drop-privs")], "/tmp/sock")
        .envelopes();
    assert_eq!(drop_privs[0]["owner"], false);

    let second_drop_privs = state
        .handle_request_for_session(&mut session, &[json!("debug-drop-privs")], "/tmp/sock")
        .envelopes();
    assert!(
        second_drop_privs[0]["error"]
            .as_str()
            .unwrap()
            .contains("process owner")
    );
}
