/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use serde_json::json;
use std::collections::BTreeSet;
use std::fs;
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::fs::symlink;

pub mod common;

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
    assert_eq!(responses[0]["unix_domain"], "/tmp/sock");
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
fn empty_request_surface_matches_upstream_invalid_command_shape() {
    let _guard = protocol_surface_test_lock();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[], "/tmp/sock");
    assert_eq!(responses.len(), 1);
    assert_eq!(
        responses[0]["error"],
        "watchman::CommandValidationError: failed to validate command: invalid command (expected an array with some elements!)"
    );
}

#[test]
fn non_string_command_surface_matches_upstream_invalid_command_shape() {
    let _guard = protocol_surface_test_lock();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[json!({"not":"a command"})], "/tmp/sock");
    assert_eq!(responses.len(), 1);
    assert_eq!(
        responses[0]["error"],
        "watchman::CommandValidationError: failed to validate command: invalid command: expected element 0 to be the command name"
    );
}
#[test]
fn unwatched_root_errors_match_upstream_root_resolve_shape() {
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
    assert_eq!(
        err,
        format!(
            "watchman::RootResolveError: failed to resolve root: unable to resolve root {}: failed to resolve root: directory {} is not watched",
            root.display(),
            root.display()
        )
    );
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
    assert_eq!(responses[0]["buildinfo"], watchman::BUILDINFO);
    assert_eq!(responses[0]["capabilities"]["cmd-get-pid"], true);
    assert_eq!(
        responses[0]["capabilities"]["cmd-unknown-capability"],
        false
    );
    let err = responses[0]["error"].as_str().unwrap();
    assert!(err.contains("client required capabilities ["));
}

#[test]
fn version_required_capability_error_matches_upstream_spacing() {
    let _guard = protocol_surface_test_lock();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(
        &[
            json!("version"),
            json!({
                "required": ["cmd-unknown-capability-a", "cmd-unknown-capability-b"]
            }),
        ],
        "/tmp/sock",
    );

    assert_eq!(
        responses[0]["error"],
        "client required capabilities [cmd-unknown-capability-a, cmd-unknown-capability-b] not supported by this server"
    );
}
#[test]
fn version_without_capability_queries_omits_capabilities_but_keeps_buildinfo() {
    let _guard = protocol_surface_test_lock();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[json!("version")], "/tmp/sock");

    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0]["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(responses[0]["buildinfo"], watchman::BUILDINFO);
    assert!(responses[0].get("capabilities").is_none());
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
        "clock-sync-timeout",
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
        "cmd-global-log-level",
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
        "dedup_results",
        "field-name",
        "field-size",
        "glob_generator",
        "relative_root",
        "saved-state-local",
        "scm-git",
        "scm-hg",
        "scm-since",
        "suffix-set",
        "term-match",
        "term-pcre",
        "term-suffix",
        expected_watcher_capability(),
    ];
    for cap in expected {
        assert!(caps.iter().any(|v| v == cap));
    }
}

#[test]
fn list_capabilities_exposes_phase10_commands_with_global_log_level() {
    let _guard = protocol_surface_test_lock();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[json!("list-capabilities")], "/tmp/sock");
    let caps = responses[0]["capabilities"].as_array().unwrap();

    for capability in [
        "cmd-find",
        "cmd-get-config",
        "cmd-global-log-level",
        "cmd-get-log",
        "cmd-log",
        "cmd-log-level",
    ] {
        assert!(caps.iter().any(|value| value == capability));
    }
}

#[test]
fn global_log_level_matches_upstream_surface() {
    let _guard = protocol_surface_test_lock();
    watchman::logging::reset_for_test();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[json!("global-log-level"), json!("off")], "/tmp/sock");
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0]["log_level"], "off");
    assert_eq!(
        watchman::logging::log_level(),
        watchman::logging::LogLevel::Off
    );
}

#[test]
fn list_capabilities_reports_supported_query_features() {
    let _guard = protocol_surface_test_lock();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[json!("list-capabilities")], "/tmp/sock");
    let caps = responses[0]["capabilities"].as_array().unwrap();

    for capability in [
        "clock-sync-timeout",
        "dedup_results",
        "wildmatch",
        "glob_generator",
        "relative_root",
        "suffix-set",
    ] {
        assert!(caps.iter().any(|value| value == capability));
    }
}

#[test]
fn version_reports_term_field_and_watcher_capabilities() {
    let _guard = protocol_surface_test_lock();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(
        &[
            json!("version"),
            json!({
                "optional": [
                    "term-match",
                    "term-pcre",
                    "term-exists",
                    "field-name",
                    "field-size",
                    "field-atime",
                    expected_watcher_capability()
                ]
            }),
        ],
        "/tmp/sock",
    );

    assert_eq!(responses.len(), 1);
    for capability in [
        "term-match",
        "term-pcre",
        "term-exists",
        "field-name",
        "field-size",
        "field-atime",
        expected_watcher_capability(),
    ] {
        assert_eq!(responses[0]["capabilities"][capability], true);
    }
}

#[test]
fn list_capabilities_matches_upstream_host_set_except_intentional_scope_downs() {
    let _guard = protocol_surface_test_lock();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[json!("list-capabilities")], "/tmp/sock");
    let actual = responses[0]["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|value| value.as_str().map(str::to_string))
        .collect::<BTreeSet<_>>();
    let expected = upstream_expected_capabilities_for_host();
    let missing = expected
        .difference(&actual)
        .cloned()
        .collect::<BTreeSet<_>>();

    assert_eq!(
        missing,
        intentional_missing_upstream_capabilities_for_host()
    );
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
    std::fs::write(empty_root.join(".watchmanconfig"), b"{}\n").unwrap();

    let configured_root = unique_temp_root("watchman-get-config-local");
    let _ = std::fs::remove_dir_all(&configured_root);
    std::fs::create_dir_all(&configured_root).unwrap();
    std::fs::write(
        configured_root.join(".watchmanconfig"),
        br#"{"test-key":"test-value","ignore_dirs":["buck-out"]}"#,
    )
    .unwrap();

    let mut state = ProtocolState::default();
    let empty_watch =
        state.handle_request(&[json!("watch-project"), json!(empty_root)], "/tmp/sock");
    assert_eq!(
        empty_watch[0]["watch"],
        empty_root
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .as_ref()
    );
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

    std::fs::write(
        configured_root.join(".watchmanconfig"),
        br#"{"test-key":"updated","ignore_dirs":["gen"]}"#,
    )
    .unwrap();
    let stale = state.handle_request(&[json!("get-config"), json!(configured_root)], "/tmp/sock");
    assert_eq!(
        stale[0]["config"],
        json!({"test-key":"test-value","ignore_dirs":["buck-out"]})
    );
}

#[test]
fn log_commands_validate_and_write_to_the_configured_logfile() {
    let _guard = protocol_surface_test_lock();
    watchman::logging::reset_for_test();
    let log_path = unique_temp_root("watchman-log-surface");
    watchman::logging::initialize(Some(&log_path), watchman::logging::LogLevel::Err, false)
        .unwrap();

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
    assert_eq!(
        watchman::logging::log_level(),
        watchman::logging::LogLevel::Debug
    );

    let get_log = state.handle_request(&[json!("get-log")], "/tmp/sock");
    assert_eq!(get_log[0]["log"], json!(log_path.display().to_string()));

    let logged = state.handle_request(
        &[json!("log"), json!("debug"), json!("phase10 test line")],
        "/tmp/sock",
    );
    assert_eq!(logged[0]["logged"], true);
    let contents = std::fs::read_to_string(&log_path).unwrap();
    assert!(contents.contains("phase10 test line"));

    let off = state.handle_request(&[json!("log-level"), json!("off")], "/tmp/sock");
    assert_eq!(off[0]["log_level"], "off");
    assert_eq!(
        watchman::logging::log_level(),
        watchman::logging::LogLevel::Off
    );

    let logged_while_off = state.handle_request(
        &[json!("log"), json!("debug"), json!("suppressed line")],
        "/tmp/sock",
    );
    assert_eq!(logged_while_off[0]["logged"], true);
    let contents = std::fs::read_to_string(&log_path).unwrap();
    assert!(!contents.contains("suppressed line"));
}

#[test]
fn global_log_level_errors_use_global_command_name() {
    let _guard = protocol_surface_test_lock();
    watchman::logging::reset_for_test();

    let mut state = ProtocolState::default();

    let wrong_arity = state.handle_request(&[json!("global-log-level")], "/tmp/sock");
    assert_eq!(
        wrong_arity[0]["error"],
        json!("wrong number of arguments to 'global-log-level'")
    );

    let invalid_level =
        state.handle_request(&[json!("global-log-level"), json!("invalid")], "/tmp/sock");
    assert_eq!(
        invalid_level[0]["error"],
        json!("invalid log level for 'global-log-level'")
    );
}

#[test]
fn verbose_flag_implies_debug_level_when_no_logfile_is_set() {
    let _guard = protocol_surface_test_lock();
    watchman::logging::reset_for_test();
    watchman::logging::initialize(None, watchman::logging::LogLevel::Err, true).unwrap();

    assert!(watchman::logging::is_verbose());
    assert_eq!(
        watchman::logging::log_level(),
        watchman::logging::LogLevel::Debug
    );

    watchman::logging::reset_for_test();
}

#[test]
fn verbose_flag_keeps_explicit_log_level_when_logfile_is_set() {
    let _guard = protocol_surface_test_lock();
    watchman::logging::reset_for_test();
    let log_path = unique_temp_root("watchman-verbose-logfile");
    watchman::logging::initialize(Some(&log_path), watchman::logging::LogLevel::Err, true).unwrap();

    assert!(watchman::logging::is_verbose());
    assert_eq!(
        watchman::logging::log_level(),
        watchman::logging::LogLevel::Err
    );

    watchman::logging::write_log(watchman::logging::LogLevel::Err, "verbose-with-logfile").unwrap();

    let contents = std::fs::read_to_string(&log_path).unwrap();
    assert!(contents.contains("verbose-with-logfile"));

    watchman::logging::reset_for_test();
    let _ = std::fs::remove_file(&log_path);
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

#[test]
fn watcher_identity_is_consistent_across_watch_and_debug_surfaces() {
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("watchman-protocol-watcher-identity");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let configured_watcher = expected_watcher_name();
    std::fs::write(
        root.join(".watchmanconfig"),
        format!("{{\n  \"watcher\": \"{configured_watcher}\"\n}}\n"),
    )
    .unwrap();

    let mut state = ProtocolState::default();
    let watch = state.handle_request(&[json!("watch-project"), json!(root.clone())], "/tmp/sock");
    assert_eq!(watch.len(), 1);
    assert_eq!(watch[0]["watcher"], json!(configured_watcher));

    let root_status = state.handle_request(
        &[json!("debug-root-status"), json!(root.clone())],
        "/tmp/sock",
    );
    assert_eq!(
        root_status[0]["root_status"]["watcher"],
        watch[0]["watcher"]
    );

    let watcher_info =
        state.handle_request(&[json!("debug-watcher-info"), json!(root)], "/tmp/sock");
    assert_eq!(
        watcher_info[0]["watcher-debug-info"]["watcher"],
        watch[0]["watcher"]
    );
}

#[test]
fn capability_advertisement_remains_platform_driven_after_configured_watcher_selection() {
    let _guard = protocol_surface_test_lock();
    let _env_guard = common::env_lock().lock().unwrap();
    let config = unique_temp_root("watchman-protocol-capability-platform-driven");
    let previous_config = std::env::var_os("WATCHMAN_CONFIG_FILE");
    std::fs::write(
        &config,
        format!(
            "{{\n  \"watcher\": \"{}\"\n}}\n",
            configured_extra_watcher_name()
        ),
    )
    .unwrap();
    std::env::set_var("WATCHMAN_CONFIG_FILE", &config);
    watchman::config::reload_global_config().unwrap();

    let mut state = ProtocolState::default();
    let before = state.handle_request(
        &[
            json!("version"),
            json!({
                "optional": [
                    expected_watcher_capability(),
                    configured_extra_watcher_capability(),
                ]
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(
        before[0]["capabilities"][expected_watcher_capability()],
        true
    );
    assert_eq!(
        before[0]["capabilities"][configured_extra_watcher_capability()],
        true
    );

    let root = unique_temp_root("watchman-protocol-capability-platform-driven-root");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    let watch = state.handle_request(&[json!("watch-project"), json!(root.clone())], "/tmp/sock");
    let error = watch[0]["error"].as_str().unwrap();
    assert!(error.contains(&format!(
        "unsupported watcher backend `{}`",
        configured_extra_watcher_name()
    )));

    let listed = state.handle_request(&[json!("list-capabilities")], "/tmp/sock");
    let caps = listed[0]["capabilities"].as_array().unwrap();
    assert!(
        caps.iter()
            .any(|value| value == expected_watcher_capability())
    );
    assert!(
        caps.iter()
            .any(|value| value == configured_extra_watcher_capability())
    );

    let after = state.handle_request(
        &[
            json!("version"),
            json!({
                "optional": [
                    expected_watcher_capability(),
                    configured_extra_watcher_capability(),
                ]
            }),
        ],
        "/tmp/sock",
    );
    assert_eq!(
        after[0]["capabilities"][expected_watcher_capability()],
        true
    );
    assert_eq!(
        after[0]["capabilities"][configured_extra_watcher_capability()],
        true
    );

    if let Some(value) = previous_config {
        std::env::set_var("WATCHMAN_CONFIG_FILE", value);
    } else {
        std::env::remove_var("WATCHMAN_CONFIG_FILE");
    }
    let _ = watchman::config::reload_global_config();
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

fn expected_watcher_capability() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "watcher-fsevents"
    }

    #[cfg(not(target_os = "macos"))]
    {
        "watcher-inotify"
    }
}

fn configured_extra_watcher_name() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "kqueue"
    }

    #[cfg(not(target_os = "macos"))]
    {
        "eden"
    }
}

fn configured_extra_watcher_capability() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "watcher-kqueue"
    }

    #[cfg(not(target_os = "macos"))]
    {
        "watcher-eden"
    }
}

fn upstream_expected_capabilities_for_host() -> BTreeSet<String> {
    let mut expected = BTreeSet::from([
        "bser-v2".to_string(),
        "clock-sync-timeout".to_string(),
        "cmd-clock".to_string(),
        "cmd-debug-ageout".to_string(),
        "cmd-debug-contenthash".to_string(),
        "cmd-debug-drop-privs".to_string(),
        "cmd-debug-get-asserted-states".to_string(),
        "cmd-debug-get-subscriptions".to_string(),
        "cmd-debug-poison".to_string(),
        "cmd-debug-recrawl".to_string(),
        "cmd-debug-root-status".to_string(),
        "cmd-debug-set-parallel-crawl".to_string(),
        "cmd-debug-set-subscriptions-paused".to_string(),
        "cmd-debug-show-cursors".to_string(),
        "cmd-debug-status".to_string(),
        "cmd-debug-symlink-target-cache".to_string(),
        "cmd-debug-watcher-info".to_string(),
        "cmd-debug-watcher-info-clear".to_string(),
        "cmd-find".to_string(),
        "cmd-flush-subscriptions".to_string(),
        "cmd-get-config".to_string(),
        "cmd-get-log".to_string(),
        "cmd-get-pid".to_string(),
        "cmd-get-sockname".to_string(),
        "cmd-global-log-level".to_string(),
        "cmd-list-capabilities".to_string(),
        "cmd-log".to_string(),
        "cmd-log-level".to_string(),
        "cmd-query".to_string(),
        "cmd-shutdown-server".to_string(),
        "cmd-since".to_string(),
        "cmd-state-enter".to_string(),
        "cmd-state-leave".to_string(),
        "cmd-subscribe".to_string(),
        "cmd-trigger".to_string(),
        "cmd-trigger-del".to_string(),
        "cmd-trigger-list".to_string(),
        "cmd-unsubscribe".to_string(),
        "cmd-version".to_string(),
        "cmd-watch".to_string(),
        "cmd-watch-del".to_string(),
        "cmd-watch-del-all".to_string(),
        "cmd-watch-list".to_string(),
        "cmd-watch-project".to_string(),
        "dedup_results".to_string(),
        "field-atime".to_string(),
        "field-atime_f".to_string(),
        "field-atime_ms".to_string(),
        "field-atime_ns".to_string(),
        "field-atime_us".to_string(),
        "field-cclock".to_string(),
        "field-content.sha1hex".to_string(),
        "field-ctime".to_string(),
        "field-ctime_f".to_string(),
        "field-ctime_ms".to_string(),
        "field-ctime_ns".to_string(),
        "field-ctime_us".to_string(),
        "field-dev".to_string(),
        "field-exists".to_string(),
        "field-gid".to_string(),
        "field-ino".to_string(),
        "field-mode".to_string(),
        "field-mtime".to_string(),
        "field-mtime_f".to_string(),
        "field-mtime_ms".to_string(),
        "field-mtime_ns".to_string(),
        "field-mtime_us".to_string(),
        "field-name".to_string(),
        "field-new".to_string(),
        "field-nlink".to_string(),
        "field-oclock".to_string(),
        "field-size".to_string(),
        "field-symlink_target".to_string(),
        "field-type".to_string(),
        "field-uid".to_string(),
        "glob_generator".to_string(),
        "relative_root".to_string(),
        "saved-state-local".to_string(),
        "scm-git".to_string(),
        "scm-hg".to_string(),
        "scm-since".to_string(),
        "suffix-set".to_string(),
        "term-allof".to_string(),
        "term-anyof".to_string(),
        "term-dirname".to_string(),
        "term-empty".to_string(),
        "term-exists".to_string(),
        "term-false".to_string(),
        "term-idirname".to_string(),
        "term-imatch".to_string(),
        "term-iname".to_string(),
        "term-ipcre".to_string(),
        "term-match".to_string(),
        "term-name".to_string(),
        "term-not".to_string(),
        "term-pcre".to_string(),
        "term-since".to_string(),
        "term-size".to_string(),
        "term-suffix".to_string(),
        "term-true".to_string(),
        "term-type".to_string(),
        "watcher-eden".to_string(),
        "wildmatch".to_string(),
        "wildmatch-multislash".to_string(),
    ]);

    #[cfg(target_os = "macos")]
    {
        expected.insert("watcher-fsevents".to_string());
        expected.insert("watcher-kqueue".to_string());
        expected.insert("watcher-kqueue+fsevents".to_string());
        expected.insert("cmd-debug-kqueue-and-fsevents-recrawl".to_string());
        expected.insert("cmd-debug-fsevents-inject-drop".to_string());
    }

    #[cfg(target_os = "linux")]
    {
        expected.insert("watcher-inotify".to_string());
    }

    #[cfg(target_os = "windows")]
    {
        expected.insert("watcher-win32".to_string());
    }

    expected
}

fn intentional_missing_upstream_capabilities_for_host() -> BTreeSet<String> {
    let missing = BTreeSet::new();

    #[cfg(target_os = "windows")]
    {
        let mut missing = missing;
        missing.insert("watcher-win32".to_string());
        return missing;
    }

    missing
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
fn debug_poison_returns_message_string_not_boolean() {
    let _guard = protocol_surface_test_lock();
    watchman::poison::clear_poison_state_for_test();

    let mut state = ProtocolState::default();
    let responses = state.handle_request(
        &[json!("debug-poison"), json!("/tmp/test-root")],
        "/tmp/sock",
    );
    assert_eq!(responses.len(), 1);
    let response = &responses[0];

    // Should have a "poison" field with the actual message string (not a boolean).
    let poison = response["poison"]
        .as_str()
        .expect("poison should be a string");
    assert!(poison.contains("A non-recoverable condition has triggered"));
    assert!(poison.contains("/tmp/test-root"));
    assert!(poison.contains("All requests will continue to fail"));

    // Should NOT have a "poisoned" boolean field.
    assert!(
        response.get("poisoned").is_none(),
        "response should not include 'poisoned' field, got: {response}"
    );

    watchman::poison::clear_poison_state_for_test();
}

#[test]
fn non_owner_cannot_mutate_watch_state_or_shutdown() {
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("protocol-surface-non-owner");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    let alt_root = unique_temp_root("protocol-surface-non-owner-alt");
    std::fs::create_dir_all(&alt_root).unwrap();

    let mut state = ProtocolState::default();
    let mut session = ClientSession::default();

    let initial_watch = state
        .handle_request_for_session(
            &mut session,
            &[json!("watch"), json!(root.clone())],
            "/tmp/sock",
        )
        .envelopes();
    assert!(initial_watch[0].get("watch").is_some());

    let drop_privs = state
        .handle_request_for_session(&mut session, &[json!("debug-drop-privs")], "/tmp/sock")
        .envelopes();
    assert_eq!(drop_privs[0]["owner"], false);

    let rewatch_existing = state
        .handle_request_for_session(
            &mut session,
            &[json!("watch"), json!(root.clone())],
            "/tmp/sock",
        )
        .envelopes();
    assert!(rewatch_existing[0].get("watch").is_some());

    let watch_new_root = state
        .handle_request_for_session(
            &mut session,
            &[json!("watch"), json!(alt_root)],
            "/tmp/sock",
        )
        .envelopes();
    assert!(
        watch_new_root[0]["error"]
            .as_str()
            .unwrap()
            .contains("process owner")
    );

    let watch_del = state
        .handle_request_for_session(
            &mut session,
            &[json!("watch-del"), json!(root.clone())],
            "/tmp/sock",
        )
        .envelopes();
    assert!(
        watch_del[0]["error"]
            .as_str()
            .unwrap()
            .contains("process owner")
    );

    let trigger = state
        .handle_request_for_session(
            &mut session,
            &[
                json!("trigger"),
                json!(root.clone()),
                json!({
                    "name": "non-owner-trigger",
                    "command": ["/bin/true"],
                }),
            ],
            "/tmp/sock",
        )
        .envelopes();
    assert!(
        trigger[0]["error"]
            .as_str()
            .unwrap()
            .contains("process owner")
    );

    let shutdown = state
        .handle_request_for_session(&mut session, &[json!("shutdown-server")], "/tmp/sock")
        .envelopes();
    assert!(
        shutdown[0]["error"]
            .as_str()
            .unwrap()
            .contains("process owner")
    );
}

#[test]
fn socket_requests_require_absolute_root_paths() {
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("protocol-surface-absolute-root");
    std::fs::create_dir_all(&root).unwrap();

    let mut state = ProtocolState::default();
    let relative_watch = state.handle_request(&[json!("watch"), json!(".")], "/tmp/sock");
    assert!(
        relative_watch[0]["error"]
            .as_str()
            .unwrap()
            .contains("absolute")
    );

    let absolute_watch = state.handle_request(&[json!("watch"), json!(root)], "/tmp/sock");
    assert!(absolute_watch[0].get("watch").is_some());
}

#[test]
fn watch_del_errors_when_root_is_not_watched() {
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("protocol-surface-watch-del-unwatched");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

    let mut state = ProtocolState::default();
    let watched = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    assert!(watched[0].get("watch").is_some());

    let deleted = state.handle_request(&[json!("watch-del"), json!(root.clone())], "/tmp/sock");
    assert_eq!(deleted[0]["watch-del"], true);

    let missing = state.handle_request(&[json!("watch-del"), json!(root)], "/tmp/sock");
    assert!(
        missing[0]["error"]
            .as_str()
            .unwrap()
            .contains("is not watched")
    );
}

#[test]
fn type_query_reports_upstream_compatible_validation_errors() {
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("protocol-surface-type-errors");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

    let mut state = ProtocolState::default();
    let watched = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    assert!(watched[0].get("watch").is_some());

    let invalid_type = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"expression": ["type", "x"]}),
        ],
        "/tmp/sock",
    );
    assert!(
        invalid_type[0]["error"]
            .as_str()
            .unwrap()
            .contains("invalid type string 'x'")
    );

    let missing_arg = state.handle_request(
        &[
            json!("query"),
            json!(root.clone()),
            json!({"expression": ["type"]}),
        ],
        "/tmp/sock",
    );
    assert!(
        missing_arg[0]["error"]
            .as_str()
            .unwrap()
            .contains("\"type\" term requires a type string parameter")
    );

    let non_string = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({"expression": ["type", 123]}),
        ],
        "/tmp/sock",
    );
    assert!(
        non_string[0]["error"]
            .as_str()
            .unwrap()
            .contains("First parameter to \"type\" term must be a type string")
    );
}

#[test]
fn invalid_query_sync_timeout_uses_query_parse_error_prefix() {
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("protocol-surface-query-parse");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

    let mut state = ProtocolState::default();
    let watch = state.handle_request(&[json!("watch"), json!(root)], "/tmp/sock");
    let watch_root = watch[0]["watch"].clone();

    let response = state.handle_request(
        &[
            json!("query"),
            watch_root,
            json!({"fields": ["name"], "sync_timeout": -1}),
        ],
        "/tmp/sock",
    );
    assert!(
        response[0]["error"]
            .as_str()
            .unwrap()
            .starts_with("watchman::QueryParseError: failed to parse query:")
    );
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

    let contenthash = state.handle_request(&[json!("debug-contenthash"), json!(root)], "/tmp/sock");
    assert_eq!(contenthash[0]["cacheHit"], 0);
    assert_eq!(contenthash[0]["cacheMiss"], 0);
    assert_eq!(contenthash[0]["size"], 0);
    assert_eq!(contenthash[0]["items"], 0);
    assert_eq!(contenthash[0]["maxItems"], 131072);
    assert_eq!(
        contenthash[0]["negativeCacheItems"],
        serde_json::Value::Null
    );

    let symlink_target_cache = state.handle_request(
        &[json!("debug-symlink-target-cache"), json!(root)],
        "/tmp/sock",
    );
    assert_eq!(symlink_target_cache[0]["cacheHit"], 0);
    assert_eq!(symlink_target_cache[0]["cacheMiss"], 0);
    assert_eq!(symlink_target_cache[0]["size"], 0);
    assert_eq!(symlink_target_cache[0]["items"], 0);
    assert_eq!(symlink_target_cache[0]["maxItems"], 32768);
    assert_eq!(
        symlink_target_cache[0]["negativeCacheItems"],
        serde_json::Value::Null
    );

    let parallel = state.handle_request(
        &[json!("debug-set-parallel-crawl"), json!(root), json!(false)],
        "/tmp/sock",
    );
    assert_eq!(parallel[0]["enable_parallel_crawl"], false);
}

#[cfg(unix)]
#[test]
fn debug_contenthash_reports_root_scoped_cache_stats_after_queries() {
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("watchman-phase11-debug-cache-stats");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    std::fs::write(root.join("hashed.txt"), b"one\n").unwrap();
    symlink("hashed.txt", root.join("link")).unwrap();

    let mut state = ProtocolState::default();
    state.handle_request(&[json!("watch"), json!(root)], "/tmp/sock");

    let contenthash_before =
        state.handle_request(&[json!("debug-contenthash"), json!(root)], "/tmp/sock");
    assert_eq!(contenthash_before[0]["cacheHit"], 0);
    assert_eq!(contenthash_before[0]["cacheMiss"], 0);
    assert_eq!(contenthash_before[0]["size"], 0);
    assert_eq!(contenthash_before[0]["maxItems"], 131072);
    assert_eq!(
        contenthash_before[0]["negativeCacheItems"],
        serde_json::Value::Null
    );

    let symlink_before = state.handle_request(
        &[json!("debug-symlink-target-cache"), json!(root)],
        "/tmp/sock",
    );
    assert_eq!(symlink_before[0]["cacheHit"], 0);
    assert_eq!(symlink_before[0]["cacheMiss"], 0);
    assert_eq!(symlink_before[0]["size"], 0);
    assert_eq!(symlink_before[0]["maxItems"], 32768);
    assert_eq!(
        symlink_before[0]["negativeCacheItems"],
        serde_json::Value::Null
    );

    let _ = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({
                "expression": ["name", "hashed.txt"],
                "fields": ["name", "content.sha1hex"],
                "sync_timeout": 0,
            }),
        ],
        "/tmp/sock",
    );
    let _ = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({
                "expression": ["name", "link"],
                "fields": ["name", "symlink_target"],
                "sync_timeout": 0,
            }),
        ],
        "/tmp/sock",
    );

    let contenthash_after_first =
        state.handle_request(&[json!("debug-contenthash"), json!(root)], "/tmp/sock");
    assert_eq!(contenthash_after_first[0]["cacheHit"], 0);
    assert_eq!(contenthash_after_first[0]["cacheMiss"], 1);
    assert_eq!(contenthash_after_first[0]["cacheEvict"], 0);
    assert_eq!(contenthash_after_first[0]["size"], 1);
    assert_eq!(contenthash_after_first[0]["items"], 1);
    assert_eq!(contenthash_after_first[0]["hits"], 0);
    assert_eq!(contenthash_after_first[0]["misses"], 1);
    assert_eq!(contenthash_after_first[0]["evictions"], 0);
    assert_eq!(
        contenthash_after_first[0]["negativeCacheItems"],
        serde_json::Value::Null
    );

    let symlink_after_first = state.handle_request(
        &[json!("debug-symlink-target-cache"), json!(root)],
        "/tmp/sock",
    );
    assert_eq!(symlink_after_first[0]["cacheHit"], 0);
    assert_eq!(symlink_after_first[0]["cacheMiss"], 1);
    assert_eq!(symlink_after_first[0]["cacheEvict"], 0);
    assert_eq!(symlink_after_first[0]["size"], 1);
    assert_eq!(symlink_after_first[0]["items"], 1);
    assert_eq!(symlink_after_first[0]["hits"], 0);
    assert_eq!(symlink_after_first[0]["misses"], 1);
    assert_eq!(symlink_after_first[0]["evictions"], 0);
    assert_eq!(
        symlink_after_first[0]["negativeCacheItems"],
        serde_json::Value::Null
    );

    let _ = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({
                "expression": ["name", "hashed.txt"],
                "fields": ["name", "content.sha1hex"],
                "sync_timeout": 0,
            }),
        ],
        "/tmp/sock",
    );
    let _ = state.handle_request(
        &[
            json!("query"),
            json!(root),
            json!({
                "expression": ["name", "link"],
                "fields": ["name", "symlink_target"],
                "sync_timeout": 0,
            }),
        ],
        "/tmp/sock",
    );

    let contenthash_after_second =
        state.handle_request(&[json!("debug-contenthash"), json!(root)], "/tmp/sock");
    assert_eq!(contenthash_after_second[0]["cacheHit"], 1);
    assert_eq!(contenthash_after_second[0]["cacheMiss"], 1);
    assert_eq!(contenthash_after_second[0]["size"], 1);
    assert_eq!(contenthash_after_second[0]["hits"], 1);
    assert_eq!(contenthash_after_second[0]["misses"], 1);
    assert_eq!(
        contenthash_after_second[0]["negativeCacheItems"],
        serde_json::Value::Null
    );

    let symlink_after_second = state.handle_request(
        &[json!("debug-symlink-target-cache"), json!(root)],
        "/tmp/sock",
    );
    assert_eq!(symlink_after_second[0]["cacheHit"], 1);
    assert_eq!(symlink_after_second[0]["cacheMiss"], 1);
    assert_eq!(symlink_after_second[0]["size"], 1);
    assert_eq!(symlink_after_second[0]["hits"], 1);
    assert_eq!(symlink_after_second[0]["misses"], 1);
    assert_eq!(
        symlink_after_second[0]["negativeCacheItems"],
        serde_json::Value::Null
    );
}

#[cfg(unix)]
#[test]
fn debug_cache_commands_respect_zero_item_cache_config() {
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("watchman-phase11-debug-cache-disabled");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join(".watchmanconfig"),
        br#"{"content_hash_max_items":0,"symlink_target_max_items":0}"#,
    )
    .unwrap();
    std::fs::write(root.join("hashed.txt"), b"one\n").unwrap();
    symlink("hashed.txt", root.join("link")).unwrap();

    let mut state = ProtocolState::default();
    state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    for _ in 0..2 {
        let _ = state.handle_request(
            &[
                json!("query"),
                json!(root.clone()),
                json!({
                    "expression": ["name", "hashed.txt"],
                    "fields": ["name", "content.sha1hex"],
                }),
            ],
            "/tmp/sock",
        );
        let _ = state.handle_request(
            &[
                json!("query"),
                json!(root.clone()),
                json!({
                    "expression": ["name", "link"],
                    "fields": ["name", "symlink_target"],
                }),
            ],
            "/tmp/sock",
        );
    }

    let contenthash = state.handle_request(
        &[json!("debug-contenthash"), json!(root.clone())],
        "/tmp/sock",
    );
    assert_eq!(contenthash[0]["cacheHit"], 0);
    assert_eq!(contenthash[0]["cacheMiss"], 2);
    assert_eq!(contenthash[0]["size"], 0);
    assert_eq!(contenthash[0]["items"], 0);
    assert_eq!(contenthash[0]["maxItems"], 0);

    let symlink_stats = state.handle_request(
        &[json!("debug-symlink-target-cache"), json!(root)],
        "/tmp/sock",
    );
    assert_eq!(symlink_stats[0]["cacheHit"], 0);
    assert_eq!(symlink_stats[0]["cacheMiss"], 2);
    assert_eq!(symlink_stats[0]["size"], 0);
    assert_eq!(symlink_stats[0]["items"], 0);
    assert_eq!(symlink_stats[0]["maxItems"], 0);
}

#[cfg(unix)]
#[test]
fn debug_cache_commands_reset_after_watch_del_and_rewatch() {
    let _guard = protocol_surface_test_lock();
    let root = unique_temp_root("watchman-phase11-debug-cache-reset");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
    std::fs::write(root.join("hashed.txt"), b"one\n").unwrap();
    symlink("hashed.txt", root.join("link")).unwrap();

    let mut state = ProtocolState::default();
    state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");

    for _ in 0..2 {
        let _ = state.handle_request(
            &[
                json!("query"),
                json!(root.clone()),
                json!({
                    "expression": ["name", "hashed.txt"],
                    "fields": ["name", "content.sha1hex"],
                }),
            ],
            "/tmp/sock",
        );
        let _ = state.handle_request(
            &[
                json!("query"),
                json!(root.clone()),
                json!({
                    "expression": ["name", "link"],
                    "fields": ["name", "symlink_target"],
                }),
            ],
            "/tmp/sock",
        );
    }

    let contenthash_before = state.handle_request(
        &[json!("debug-contenthash"), json!(root.clone())],
        "/tmp/sock",
    );
    assert_eq!(contenthash_before[0]["cacheHit"], 1);
    assert_eq!(contenthash_before[0]["size"], 1);

    let symlink_before = state.handle_request(
        &[json!("debug-symlink-target-cache"), json!(root.clone())],
        "/tmp/sock",
    );
    assert_eq!(symlink_before[0]["cacheHit"], 1);
    assert_eq!(symlink_before[0]["size"], 1);

    let deleted = state.handle_request(&[json!("watch-del"), json!(root.clone())], "/tmp/sock");
    assert_eq!(deleted[0]["watch-del"], true);

    let rewatches = state.handle_request(&[json!("watch"), json!(root.clone())], "/tmp/sock");
    assert_eq!(rewatches[0]["watch"], json!(root));

    let contenthash_after = state.handle_request(
        &[json!("debug-contenthash"), json!(root.clone())],
        "/tmp/sock",
    );
    assert_eq!(contenthash_after[0]["cacheHit"], 0);
    assert_eq!(contenthash_after[0]["cacheMiss"], 0);
    assert_eq!(contenthash_after[0]["size"], 0);
    assert_eq!(contenthash_after[0]["items"], 0);

    let symlink_after = state.handle_request(
        &[json!("debug-symlink-target-cache"), json!(root)],
        "/tmp/sock",
    );
    assert_eq!(symlink_after[0]["cacheHit"], 0);
    assert_eq!(symlink_after[0]["cacheMiss"], 0);
    assert_eq!(symlink_after[0]["size"], 0);
    assert_eq!(symlink_after[0]["items"], 0);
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
