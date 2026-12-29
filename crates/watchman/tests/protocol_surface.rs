/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(test)]
use serde_json::json;
use std::collections::BTreeSet;
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::fs::symlink;

mod common;

use common::{CLOCK_SYNC_TIMEOUT_MS, env_lock, marked_root, temp_root, wait_until};
use watchman::protocol::ProtocolState;
use watchman::subscription::SessionHandle;

fn string_set(value: &serde_json::Value) -> BTreeSet<String> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry.as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn debug_status_of_an_idle_daemon_reports_no_roots_or_connections() {
    let _state = env_lock();
    let mut state = ProtocolState::default();
    let status = state.handle_request(&[json!("debug-status")]);

    assert_eq!(status[0]["roots"], json!([]));
    assert_eq!(status[0]["connections"], json!(0));
    assert_eq!(status[0]["current_global_lock_hold_ms"], json!(0.0));
}

#[test]
fn empty_request_surface_matches_upstream_invalid_command_shape() {
    let _state = env_lock();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[]);
    assert_eq!(responses.len(), 1);
    assert_eq!(
        responses[0]["error"],
        "watchman::CommandValidationError: failed to validate command: invalid command (expected an array with some elements!)"
    );
}

#[test]
fn non_string_command_surface_matches_upstream_invalid_command_shape() {
    let _state = env_lock();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[json!({"not":"a command"})]);
    assert_eq!(responses.len(), 1);
    assert_eq!(
        responses[0]["error"],
        "watchman::CommandValidationError: failed to validate command: invalid command: expected element 0 to be the command name"
    );
}
#[test]
fn unwatched_root_errors_match_upstream_root_resolve_shape() {
    let _state = env_lock();
    let (_root_dir, root) = temp_root();

    let mut state = ProtocolState::default();
    let responses =
        state.handle_request(&[json!("query"), json!(root), json!({"fields": ["name"]})]);

    let err = responses[0]["error"].as_str().unwrap();
    assert_eq!(
        err,
        format!(
            "unable to resolve root {}: directory {} is not watched",
            root.display(),
            root.display()
        )
    );
}

#[test]
fn version_with_capability_negotiation_surface() {
    let _state = env_lock();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[
        json!("version"),
        json!({
            "optional": ["cmd-get-pid"],
            "required": ["cmd-unknown-capability"]
        }),
    ]);

    assert_eq!(responses.len(), 1);
    // Legacy consumers such as Django gate Watchman support on >= 4.9.
    let version = responses[0]["version"].as_str().unwrap();
    let mut parts = version.split('.').map(|part| part.parse::<u32>().unwrap());
    assert!(
        (parts.next().unwrap(), parts.next().unwrap()) >= (4, 9),
        "unexpected protocol version {version}"
    );
    assert!(responses[0].get("buildinfo").is_none());
    assert_eq!(responses[0]["capabilities"]["cmd-get-pid"], true);
    assert_eq!(
        responses[0]["capabilities"]["cmd-unknown-capability"],
        false
    );
    let err = responses[0]["error"].as_str().unwrap();
    assert_eq!(
        err,
        "client required capability `cmd-unknown-capability` is not supported by this server"
    );
}

/// Capabilities the daemon advertises on this OS according to the
/// compatibility profile.
fn advertised_capabilities() -> BTreeSet<String> {
    let profile: serde_json::Value =
        serde_json::from_str(include_str!("../../../docs/compatibility-profile.json")).unwrap();
    let protocol = &profile["protocol"];
    let mut advertised = string_set(&protocol["advertised_capabilities"]);
    advertised.extend(
        protocol["platform_native_watcher_capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|watcher| watcher["os"] == std::env::consts::OS)
            .map(|watcher| watcher["capability"].as_str().unwrap().to_owned()),
    );
    advertised
}

#[test]
fn listed_capabilities_match_the_compatibility_profile() {
    let _state = env_lock();
    let profile: serde_json::Value =
        serde_json::from_str(include_str!("../../../docs/compatibility-profile.json")).unwrap();

    let mut state = ProtocolState::default();
    let listed = state.handle_request(&[json!("list-capabilities")]);
    assert_eq!(
        string_set(&listed[0]["capabilities"]),
        advertised_capabilities()
    );

    for omitted in string_set(&profile["protocol"]["omitted_optional_capabilities"]) {
        let negotiated = state.handle_request(&[json!("version"), json!({"optional": [omitted]})]);
        assert_eq!(negotiated[0]["capabilities"][omitted], false);
    }
}

#[test]
fn every_advertised_capability_has_an_executable_witness() {
    let _state = env_lock();
    let (_dir, root) = marked_root();
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::write(root.join("sub/capability.txt"), b"present").unwrap();

    // `bser-v2` is a property of the socket protocol, not of a request handled
    // by `ProtocolState`; daemon_lifecycle exercises it over a real connection.
    let mut advertised = advertised_capabilities();
    assert!(advertised.remove("bser-v2"));

    let (mut state, _) = ProtocolState::restore_from_statefile(None, "/tmp/sock").unwrap();
    let capability_names: Vec<_> = advertised.iter().cloned().collect();
    let negotiated =
        state.handle_request(&[json!("version"), json!({"optional": capability_names})]);
    for capability in &advertised {
        assert_eq!(negotiated[0]["capabilities"][capability], true);
    }

    let watch = state.handle_request(&[json!("watch-project"), json!(&root)]);
    assert_eq!(watch[0]["watcher"], common::PLATFORM_WATCHER);
    let mut witnessed = BTreeSet::from([common::PLATFORM_WATCHER_CAPABILITY.to_owned()]);

    witness_query_capabilities(&mut state, &root, &mut witnessed);
    witness_commands(&mut state, &root, &mut witnessed);

    assert_eq!(
        witnessed, advertised,
        "every advertised capability needs a witness"
    );
}

fn witness_commands(
    state: &mut ProtocolState,
    root: &std::path::Path,
    witnessed: &mut BTreeSet<String>,
) {
    let successful = [
        (
            "cmd-clock",
            vec![
                json!("clock"),
                json!(root),
                json!({"sync_timeout": CLOCK_SYNC_TIMEOUT_MS}),
            ],
        ),
        ("cmd-find", vec![json!("find"), json!(root)]),
        ("cmd-get-config", vec![json!("get-config"), json!(root)]),
        ("cmd-get-pid", vec![json!("get-pid")]),
        ("cmd-get-sockname", vec![json!("get-sockname")]),
        ("cmd-list-capabilities", vec![json!("list-capabilities")]),
        (
            "cmd-query",
            vec![json!("query"), json!(root), json!({"fields": ["name"]})],
        ),
        (
            "cmd-trigger",
            vec![
                json!("trigger"),
                json!(root),
                json!({"name":"witness","command":["echo","ok"]}),
            ],
        ),
        ("cmd-trigger-list", vec![json!("trigger-list"), json!(root)]),
        (
            "cmd-trigger-del",
            vec![json!("trigger-del"), json!(root), json!("witness")],
        ),
        ("cmd-version", vec![json!("version")]),
        ("cmd-watch-list", vec![json!("watch-list")]),
        ("cmd-watch-del-all", vec![json!("watch-del-all")]),
    ];
    for (capability, request) in successful {
        let response = state.handle_request(&request);
        assert!(
            response[0].get("error").is_none(),
            "{capability}: {response:?}"
        );
        witnessed.insert(capability.to_owned());
    }

    let watch = state.handle_request(&[json!("watch-project"), json!(root)]);
    assert!(watch[0].get("error").is_none());
    witnessed.insert("cmd-watch-project".to_owned());
    let deleted = state.handle_request(&[json!("watch-del"), json!(root)]);
    assert_eq!(deleted[0]["watch-del"], true);
    witnessed.insert("cmd-watch-del".to_owned());

    let shutdown = state.handle_request(&[json!("shutdown-server")]);
    assert_eq!(shutdown[0]["shutdown-server"], true);
    witnessed.insert("cmd-shutdown-server".to_owned());
}

fn witness_query_capabilities(
    state: &mut ProtocolState,
    root: &std::path::Path,
    witnessed: &mut BTreeSet<String>,
) {
    let fields = [
        "cclock",
        "content.sha1hex",
        "atime",
        "atime_f",
        "atime_ms",
        "atime_ns",
        "atime_us",
        "ctime",
        "ctime_f",
        "ctime_ms",
        "ctime_ns",
        "ctime_us",
        "dev",
        "exists",
        "gid",
        "ino",
        "mode",
        "mtime",
        "mtime_f",
        "mtime_ms",
        "mtime_ns",
        "mtime_us",
        "name",
        "new",
        "nlink",
        "oclock",
        "size",
        "symlink_target",
        "type",
        "uid",
    ];
    successful_query(state, root, json!({"fields": fields}));
    witnessed.extend(fields.map(|field| format!("field-{field}")));

    let expressions = [
        ("term-allof", json!(["allof", "true", "exists"])),
        ("term-anyof", json!(["anyof", "true", "false"])),
        (
            "term-dirname",
            json!(["dirname", "sub", ["depth", "ge", 0]]),
        ),
        ("term-empty", json!(["empty"])),
        ("term-exists", json!(["exists"])),
        ("term-false", json!("false")),
        (
            "term-idirname",
            json!(["idirname", "SUB", ["depth", "ge", 0]]),
        ),
        ("term-imatch", json!(["imatch", "*.TXT", "wholename"])),
        ("term-iname", json!(["iname", "CAPABILITY.TXT"])),
        (
            "term-ipcre",
            json!(["ipcre", "CAPABILITY\\.TXT$", "wholename"]),
        ),
        ("term-match", json!(["match", "*.txt", "wholename"])),
        ("term-name", json!(["name", "capability.txt"])),
        ("term-not", json!(["not", "false"])),
        (
            "term-pcre",
            json!(["pcre", "capability\\.txt$", "wholename"]),
        ),
        ("term-since", json!(["since", "c:0:0"])),
        ("term-size", json!(["size", "ge", 0])),
        ("term-suffix", json!(["suffix", "txt"])),
        ("term-true", json!("true")),
        ("term-type", json!(["type", "f"])),
    ];
    for (capability, expression) in expressions {
        successful_query(
            state,
            root,
            json!({"fields": ["name"], "expression": expression}),
        );
        witnessed.insert(capability.to_owned());
    }

    successful_query(state, root, json!({"fields": ["name"], "glob": ["*.txt"]}));
    witnessed.insert("glob_generator".to_owned());
    successful_query(
        state,
        root,
        json!({"fields": ["name"], "relative_root": "sub"}),
    );
    witnessed.insert("relative_root".to_owned());
    successful_query(state, root, json!({"fields": ["name"], "suffix": ["txt"]}));
    witnessed.insert("suffix-set".to_owned());
    successful_query(
        state,
        root,
        json!({"fields": ["name"], "dedup_results": true}),
    );
    witnessed.insert("dedup_results".to_owned());
    successful_query(
        state,
        root,
        json!({"fields": ["name"], "expression": ["match", "**/*.txt", "wholename"]}),
    );
    witnessed.extend(["wildmatch".to_owned(), "wildmatch-multislash".to_owned()]);

    let clock = state.handle_request(&[
        json!("clock"),
        json!(root),
        json!({"sync_timeout": CLOCK_SYNC_TIMEOUT_MS}),
    ]);
    assert!(clock[0]["clock"].as_str().is_some(), "{clock:?}");
    witnessed.insert("clock-sync-timeout".to_owned());
}

fn successful_query(state: &mut ProtocolState, root: &std::path::Path, query: serde_json::Value) {
    let response = state.handle_request(&[json!("query"), json!(root), query]);
    assert!(response[0].get("error").is_none(), "{response:?}");
}

#[test]
fn version_required_capability_error_matches_upstream_spacing() {
    let _state = env_lock();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[
        json!("version"),
        json!({
            "required": ["cmd-unknown-capability-a", "cmd-unknown-capability-b"]
        }),
    ]);

    assert_eq!(
        responses[0]["error"],
        "client required capability `cmd-unknown-capability-a` is not supported by this server"
    );
}
#[test]
fn version_without_capability_queries_omit_capabilities_and_buildinfo() {
    let _state = env_lock();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[json!("version")]);

    assert_eq!(responses.len(), 1);
    assert!(responses[0]["version"].is_string());
    assert!(responses[0].get("buildinfo").is_none());
    assert!(responses[0].get("capabilities").is_none());
}

#[test]
fn find_wraps_query_engine_for_default_and_pattern_queries() {
    let _state = env_lock();
    let (_root_dir, root) = marked_root();
    std::fs::write(root.join("foo.c"), b"int main() {}\n").unwrap();
    std::fs::write(root.join("bar.txt"), b"hello\n").unwrap();

    let mut state = ProtocolState::default();
    let watch = state.handle_request(&[json!("watch-project"), json!(root)]);
    assert_eq!(watch.len(), 1);

    let find_all = state.handle_request(&[json!("find"), json!(root)]);
    let all_files = find_all[0]["files"].as_array().unwrap();
    assert!(all_files.iter().any(|entry| entry["name"] == "foo.c"));
    assert!(all_files.iter().any(|entry| entry["name"] == "bar.txt"));
    assert!(find_all[0]["clock"].as_str().is_some());

    let find_pcre =
        state.handle_request(&[json!("find"), json!(root), json!("-p"), json!(".*\\.txt$")]);
    let pcre_files = find_pcre[0]["files"].as_array().unwrap();
    assert_eq!(pcre_files.len(), 1);
    assert_eq!(pcre_files[0]["name"], "bar.txt");
}

#[test]
fn get_config_returns_only_local_watchmanconfig_or_empty_object() {
    let _state = env_lock();
    let (_empty_root_dir, empty_root) = marked_root();

    let (_configured_root_dir, configured_root) = temp_root();
    std::fs::write(
        configured_root.join(".watchmanconfig"),
        br#"{"test-key":"test-value","ignore_dirs":["buck-out"]}"#,
    )
    .unwrap();

    let mut state = ProtocolState::default();
    let empty_watch = state.handle_request(&[json!("watch-project"), json!(empty_root)]);
    assert_eq!(
        empty_watch[0]["watch"],
        empty_root
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .as_ref()
    );
    state.handle_request(&[json!("watch-project"), json!(configured_root)]);

    let empty = state.handle_request(&[json!("get-config"), json!(empty_root)]);
    assert_eq!(empty[0]["config"], json!({}));

    let local = state.handle_request(&[json!("get-config"), json!(configured_root)]);
    assert_eq!(
        local[0]["config"],
        json!({"test-key":"test-value","ignore_dirs":["buck-out"]})
    );

    std::fs::write(
        configured_root.join(".watchmanconfig"),
        br#"{"test-key":"updated","ignore_dirs":["gen"]}"#,
    )
    .unwrap();
    let stale = state.handle_request(&[json!("get-config"), json!(configured_root)]);
    assert_eq!(
        stale[0]["config"],
        json!({"test-key":"test-value","ignore_dirs":["buck-out"]})
    );
}

#[test]
fn daemon_session_subscriptions_prevent_idle_reap() {
    let _state = env_lock();
    let (_dir, root) = temp_root();
    std::fs::write(
        root.join(".watchmanconfig"),
        br#"{"idle_reap_age_seconds":1}"#,
    )
    .unwrap();

    let mut state = ProtocolState::default();
    let session = SessionHandle::new();
    let watch = state.handle_request_for_session(&session, &[json!("watch-project"), json!(root)]);
    assert_eq!(watch.len(), 1);

    let subscribe = state.handle_request_for_session(
        &session,
        &[
            json!("subscribe"),
            json!(root),
            json!("daemon_sub"),
            json!({"fields": ["name"]}),
        ],
    );
    assert_eq!(subscribe.len(), 2);

    assert_retained_past_idle_reap(&mut state, &root);

    state.close_session(&session);
    poll_until(
        &mut state,
        "the root to be reaped after session cleanup",
        |state| !is_watched(state, &root),
    );
}

#[test]
fn watch_del_purges_daemon_subscription_tracking_for_rewatched_root() {
    let _state = env_lock();
    let (_dir, root) = temp_root();
    std::fs::write(
        root.join(".watchmanconfig"),
        br#"{"idle_reap_age_seconds":1}"#,
    )
    .unwrap();

    let mut state = ProtocolState::default();
    let session = SessionHandle::new();
    let _ = state.handle_request_for_session(&session, &[json!("watch-project"), json!(root)]);
    let _ = state.handle_request_for_session(
        &session,
        &[
            json!("subscribe"),
            json!(root),
            json!("daemon_sub"),
            json!({"fields": ["name"]}),
        ],
    );

    let _ = state.handle_request(&[json!("watch-del"), json!(root)]);
    let _ = state.handle_request_for_session(&session, &[json!("version")]);
    let _ = state.handle_request(&[json!("watch-project"), json!(root)]);

    poll_until(
        &mut state,
        "the re-watched root to be reaped once watch-del purged stale subscriptions",
        |state| !is_watched(state, &root),
    );
}

#[test]
fn get_pid_returns_numeric_pid() {
    let _state = env_lock();
    let mut state = ProtocolState::default();
    let responses = state.handle_request(&[json!("get-pid")]);
    assert_eq!(responses.len(), 1);
    assert!(responses[0]["pid"].as_u64().is_some());
}

#[test]
fn unimplemented_configured_watcher_is_not_advertised() {
    let _state = env_lock();
    let (_config_dir, config_dir) = temp_root();
    let config = config_dir.join("global.json");
    std::fs::write(
        &config,
        format!(
            "{{\n  \"watcher\": \"{}\"\n}}\n",
            configured_extra_watcher_name()
        ),
    )
    .unwrap();
    let _config = common::GlobalConfig::load(&config);

    let mut state = ProtocolState::default();
    let before = state.handle_request(&[
        json!("version"),
        json!({
            "optional": [
                common::PLATFORM_WATCHER_CAPABILITY,
                configured_extra_watcher_capability(),
            ]
        }),
    ]);
    assert_eq!(
        before[0]["capabilities"][common::PLATFORM_WATCHER_CAPABILITY],
        true
    );
    assert_eq!(
        before[0]["capabilities"][configured_extra_watcher_capability()],
        false
    );

    let (_root_dir, root) = marked_root();
    let watch = state.handle_request(&[json!("watch-project"), json!(root.clone())]);
    let error = watch[0]["error"].as_str().unwrap();
    assert!(error.contains(&format!(
        "unsupported watcher backend `{}`",
        configured_extra_watcher_name()
    )));

    let listed = state.handle_request(&[json!("list-capabilities")]);
    let caps = listed[0]["capabilities"].as_array().unwrap();
    assert!(
        caps.iter()
            .any(|value| value == common::PLATFORM_WATCHER_CAPABILITY)
    );
    assert!(
        !caps
            .iter()
            .any(|value| value == configured_extra_watcher_capability())
    );

    let after = state.handle_request(&[
        json!("version"),
        json!({
            "optional": [
                common::PLATFORM_WATCHER_CAPABILITY,
                configured_extra_watcher_capability(),
            ]
        }),
    ]);
    assert_eq!(
        after[0]["capabilities"][common::PLATFORM_WATCHER_CAPABILITY],
        true
    );
    assert_eq!(
        after[0]["capabilities"][configured_extra_watcher_capability()],
        false
    );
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

#[test]
fn poll_runtime_activity_reaps_idle_roots_without_triggers_or_subscribers() {
    let _state = env_lock();
    let (_dir, root) = temp_root();
    std::fs::write(
        root.join(".watchmanconfig"),
        br#"{"idle_reap_age_seconds":1}"#,
    )
    .unwrap();

    let mut state = ProtocolState::default();
    let watch = state.handle_request(&[json!("watch-project"), json!(root)]);
    assert_eq!(watch.len(), 1);

    poll_until(&mut state, "the idle root to be reaped", |state| {
        !is_watched(state, &root)
    });
    let watch_list = state.handle_request(&[json!("watch-list")]);
    assert_eq!(watch_list[0]["roots"], json!([]));
}

#[test]
fn non_owner_cannot_mutate_watch_state_or_shutdown() {
    let _state = env_lock();
    let (_root_dir, root) = marked_root();
    let (_alt_root_dir, alt_root) = temp_root();

    let mut state = ProtocolState::default();
    let session = SessionHandle::new();

    let initial_watch =
        state.handle_request_for_session(&session, &[json!("watch"), json!(root.clone())]);
    assert!(initial_watch[0].get("watch").is_some());

    let drop_privs = state.handle_request_for_session(&session, &[json!("debug-drop-privs")]);
    assert_eq!(drop_privs[0]["owner"], false);

    let rewatch_existing =
        state.handle_request_for_session(&session, &[json!("watch"), json!(root.clone())]);
    assert!(rewatch_existing[0].get("watch").is_some());

    let watch_new_root =
        state.handle_request_for_session(&session, &[json!("watch"), json!(alt_root)]);
    assert!(
        watch_new_root[0]["error"]
            .as_str()
            .unwrap()
            .contains("process owner")
    );

    let watch_del =
        state.handle_request_for_session(&session, &[json!("watch-del"), json!(root.clone())]);
    assert!(
        watch_del[0]["error"]
            .as_str()
            .unwrap()
            .contains("process owner")
    );

    let trigger = state.handle_request_for_session(
        &session,
        &[
            json!("trigger"),
            json!(root.clone()),
            json!({
                "name": "non-owner-trigger",
                "command": ["/bin/true"],
            }),
        ],
    );
    assert!(
        trigger[0]["error"]
            .as_str()
            .unwrap()
            .contains("process owner")
    );

    let shutdown = state.handle_request_for_session(&session, &[json!("shutdown-server")]);
    assert!(
        shutdown[0]["error"]
            .as_str()
            .unwrap()
            .contains("process owner")
    );
}

#[test]
fn socket_requests_require_absolute_root_paths() {
    let _state = env_lock();
    let (_root_dir, root) = temp_root();

    let mut state = ProtocolState::default();
    let relative_watch = state.handle_request(&[json!("watch"), json!(".")]);
    assert!(
        relative_watch[0]["error"]
            .as_str()
            .unwrap()
            .contains("absolute")
    );

    let absolute_watch = state.handle_request(&[json!("watch"), json!(root)]);
    assert!(absolute_watch[0].get("watch").is_some());
}

#[test]
fn watch_del_errors_when_root_is_not_watched() {
    let _state = env_lock();
    let (_root_dir, root) = marked_root();

    let mut state = ProtocolState::default();
    let watched = state.handle_request(&[json!("watch"), json!(root.clone())]);
    assert!(watched[0].get("watch").is_some());

    let deleted = state.handle_request(&[json!("watch-del"), json!(root.clone())]);
    assert_eq!(deleted[0]["watch-del"], true);

    let missing = state.handle_request(&[json!("watch-del"), json!(root)]);
    assert!(
        missing[0]["error"]
            .as_str()
            .unwrap()
            .contains("is not watched")
    );
}

#[test]
fn type_query_reports_upstream_compatible_validation_errors() {
    let _state = env_lock();
    let (_root_dir, root) = marked_root();

    let mut state = ProtocolState::default();
    let watched = state.handle_request(&[json!("watch"), json!(root.clone())]);
    assert!(watched[0].get("watch").is_some());

    let invalid_type = state.handle_request(&[
        json!("query"),
        json!(root.clone()),
        json!({"expression": ["type", "x"]}),
    ]);
    assert!(
        invalid_type[0]["error"]
            .as_str()
            .unwrap()
            .contains("invalid type string 'x'")
    );

    let missing_arg = state.handle_request(&[
        json!("query"),
        json!(root.clone()),
        json!({"expression": ["type"]}),
    ]);
    assert!(
        missing_arg[0]["error"]
            .as_str()
            .unwrap()
            .contains("\"type\" term requires a type string parameter")
    );

    let non_string = state.handle_request(&[
        json!("query"),
        json!(root),
        json!({"expression": ["type", 123]}),
    ]);
    assert!(
        non_string[0]["error"]
            .as_str()
            .unwrap()
            .contains("First parameter to \"type\" term must be a type string")
    );
}

#[test]
fn debug_commands_report_and_mutate_root_state() {
    let _state = env_lock();
    let (_root_dir, root) = marked_root();
    std::fs::write(root.join("file.txt"), b"hello\n").unwrap();

    let mut state = ProtocolState::default();
    state.handle_request(&[json!("watch-project"), json!(root)]);

    let status = state.handle_request(&[json!("debug-status")]);
    assert_eq!(status.len(), 1);
    assert_eq!(status[0]["roots"].as_array().unwrap().len(), 1);
    assert_eq!(status[0]["clients"].as_array().unwrap().len(), 1);

    let recrawl = state.handle_request(&[json!("debug-recrawl"), json!(root)]);
    assert_eq!(recrawl[0]["recrawl"], true);
    let root_status = state.handle_request(&[json!("debug-root-status"), json!(root)]);
    assert_eq!(root_status[0]["recrawl_info"]["reason"], "debug-recrawl");
    assert_eq!(root_status[0]["root_status"]["path"], json!(root));

    let ageout = state.handle_request(&[json!("debug-ageout"), json!(root), json!(0)]);
    assert_eq!(ageout[0]["ageout"], true);

    let cursors = state.handle_request(&[json!("debug-show-cursors"), json!(root)]);
    assert_eq!(cursors[0]["cursors"], json!({}));

    let watcher = state.handle_request(&[json!("debug-watcher-info"), json!(root)]);
    assert_eq!(watcher[0]["watcher-debug-info"]["root"], json!(root));
    let clear = state.handle_request(&[json!("debug-watcher-info-clear"), json!(root)]);
    assert!(clear[0].get("error").is_none(), "{}", clear[0]);

    let parallel =
        state.handle_request(&[json!("debug-set-parallel-crawl"), json!(root), json!(false)]);
    assert_eq!(parallel[0]["enable_parallel_crawl"], false);
}

/// Upstream defaults for the two per-root caches reported by the debug
/// commands: `(command, default max items)`.
#[cfg(unix)]
const DEBUG_CACHES: [(&str, u64); 2] = [
    ("debug-contenthash", 131_072),
    ("debug-symlink-target-cache", 32768),
];

#[cfg(unix)]
fn watch_cache_fixture(state: &mut ProtocolState, config: &[u8]) -> (tempfile::TempDir, PathBuf) {
    let (dir, root) = temp_root();
    std::fs::write(root.join(".watchmanconfig"), config).unwrap();
    std::fs::write(root.join("hashed.txt"), b"one\n").unwrap();
    symlink("hashed.txt", root.join("link")).unwrap();
    state.handle_request(&[json!("watch"), json!(root)]);
    (dir, root)
}

#[cfg(unix)]
fn query_hash_and_symlink_target(state: &mut ProtocolState, root: &Path) {
    for (name, field) in [
        ("hashed.txt", "content.sha1hex"),
        ("link", "symlink_target"),
    ] {
        let response = state.handle_request(&[
            json!("query"),
            json!(root),
            json!({
                "expression": ["name", name],
                "fields": ["name", field],
                "sync_timeout": 0,
            }),
        ]);
        assert!(response[0].get("error").is_none(), "{response:?}");
    }
}

#[cfg(unix)]
fn assert_cache_stats(state: &mut ProtocolState, root: &Path, expected: &serde_json::Value) {
    for (command, default_max_items) in DEBUG_CACHES {
        let stats = state.handle_request(&[json!(command), json!(root)]);
        let mut expected = expected.clone();
        if expected["maxItems"] == json!("default") {
            expected["maxItems"] = json!(default_max_items);
        }
        for (key, value) in expected.as_object().unwrap() {
            assert_eq!(stats[0][key], *value, "{command} {key}: {}", stats[0]);
        }
    }
}

/// A root whose name is not UTF-8 is watched like any other; reporting on it
/// must not take the daemon down.
#[cfg(unix)]
#[test]
#[cfg_attr(target_os = "macos", ignore = "APFS rejects non-UTF-8 file names")]
fn debug_commands_report_a_root_whose_name_is_not_utf8() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use watchman::wire_value::{byte_string_value, path_value};

    let _state = env_lock();
    let (_dir, parent) = temp_root();
    let root = common::marked_dir(&parent.join(OsStr::from_bytes(b"root-\xff")));
    let wire_root = path_value(&root);
    assert!(wire_root.is_object(), "the root must be a byte string");
    assert_eq!(wire_root, byte_string_value(root.as_os_str().as_bytes()));

    let mut state = ProtocolState::default();
    let watched = state.handle_request(&[json!("watch-project"), wire_root.clone()]);
    assert!(watched[0].get("error").is_none(), "{watched:?}");

    for command in ["debug-root-status", "debug-watcher-info"] {
        let response = state.handle_request(&[json!(command), wire_root.clone()]);
        assert!(
            response[0].get("error").is_none(),
            "{command}: {response:?}"
        );
    }
    let status = state.handle_request(&[json!("debug-root-status"), wire_root.clone()]);
    assert_eq!(status[0]["root_status"]["path"], wire_root);
}

#[cfg(unix)]
#[test]
fn debug_cache_commands_report_root_scoped_stats_after_queries() {
    let _state = env_lock();
    let mut state = ProtocolState::default();
    let (_dir, root) = watch_cache_fixture(&mut state, b"{}\n");

    assert_cache_stats(
        &mut state,
        &root,
        &json!({
            "cacheHit": 0, "cacheMiss": 0, "size": 0, "items": 0,
            "maxItems": "default", "negativeCacheItems": null,
        }),
    );

    query_hash_and_symlink_target(&mut state, &root);
    assert_cache_stats(
        &mut state,
        &root,
        &json!({
            "cacheHit": 0, "cacheMiss": 1, "cacheEvict": 0, "size": 1, "items": 1,
            "hits": 0, "misses": 1, "evictions": 0, "negativeCacheItems": null,
        }),
    );

    query_hash_and_symlink_target(&mut state, &root);
    assert_cache_stats(
        &mut state,
        &root,
        &json!({
            "cacheHit": 1, "cacheMiss": 1, "size": 1,
            "hits": 1, "misses": 1, "negativeCacheItems": null,
        }),
    );
}

#[cfg(unix)]
#[test]
fn debug_cache_commands_respect_zero_item_cache_config() {
    let _state = env_lock();
    let mut state = ProtocolState::default();
    let (_dir, root) = watch_cache_fixture(
        &mut state,
        br#"{"content_hash_max_items":0,"symlink_target_max_items":0}"#,
    );

    query_hash_and_symlink_target(&mut state, &root);
    query_hash_and_symlink_target(&mut state, &root);
    assert_cache_stats(
        &mut state,
        &root,
        &json!({"cacheHit": 0, "cacheMiss": 2, "size": 0, "items": 0, "maxItems": 0}),
    );
}

#[cfg(unix)]
#[test]
fn debug_cache_commands_reset_after_watch_del_and_rewatch() {
    let _state = env_lock();
    let mut state = ProtocolState::default();
    let (_dir, root) = watch_cache_fixture(&mut state, b"{}\n");

    query_hash_and_symlink_target(&mut state, &root);
    query_hash_and_symlink_target(&mut state, &root);
    assert_cache_stats(&mut state, &root, &json!({"cacheHit": 1, "size": 1}));

    let deleted = state.handle_request(&[json!("watch-del"), json!(root)]);
    assert_eq!(deleted[0]["watch-del"], true);

    let rewatches = state.handle_request(&[json!("watch"), json!(root)]);
    assert_eq!(rewatches[0]["watch"], json!(root));

    assert_cache_stats(
        &mut state,
        &root,
        &json!({"cacheHit": 0, "cacheMiss": 0, "size": 0, "items": 0}),
    );
}

#[test]
fn debug_commands_report_session_subscription_state() {
    let _state = env_lock();
    let (_root_dir, root) = temp_root();

    let mut state = ProtocolState::default();
    let session = SessionHandle::new();
    state.handle_request_for_session(&session, &[json!("watch"), json!(root)]);
    state.handle_request_for_session(
        &session,
        &[
            json!("subscribe"),
            json!(root),
            json!("sub"),
            json!({"fields": ["name"]}),
        ],
    );

    let subscriptions = state
        .handle_request_for_session(&session, &[json!("debug-get-subscriptions"), json!(root)]);
    assert_eq!(subscriptions[0]["subscriptions"][0]["name"], "sub");
    assert_eq!(subscriptions[0]["subscriptions"][0]["debug_paused"], false);

    let paused = state.handle_request_for_session(
        &session,
        &[
            json!("debug-set-subscriptions-paused"),
            json!({"sub": true}),
        ],
    );
    assert_eq!(
        paused[0]["paused"]["sub"],
        json!({"old": false, "new": true})
    );

    let subscriptions = state
        .handle_request_for_session(&session, &[json!("debug-get-subscriptions"), json!(root)]);
    assert_eq!(subscriptions[0]["subscriptions"][0]["debug_paused"], true);

    state.handle_request_for_session(
        &session,
        &[json!("state-enter"), json!(root), json!({"name": "busy"})],
    );
    let states = state
        .handle_request_for_session(&session, &[json!("debug-get-asserted-states"), json!(root)]);
    assert_eq!(
        states[0]["states"],
        json!([{"name": "busy", "state": "Asserted"}])
    );

    let left = state.handle_request_for_session(
        &session,
        &[json!("state-leave"), json!(root), json!({"name": "busy"})],
    );
    assert_eq!(left[0]["state-leave"], json!("busy"));

    let drop_privs = state.handle_request_for_session(&session, &[json!("debug-drop-privs")]);
    assert_eq!(drop_privs[0]["owner"], false);

    let second_drop_privs =
        state.handle_request_for_session(&session, &[json!("debug-drop-privs")]);
    assert!(
        second_drop_privs[0]["error"]
            .as_str()
            .unwrap()
            .contains("process owner")
    );
}

/// How long a root may sit idle before the `idle_reap_age_seconds: 1` fixtures
/// make it eligible for reaping.
const IDLE_REAP_AGE: Duration = Duration::from_secs(1);

fn is_watched(state: &mut ProtocolState, root: &Path) -> bool {
    let list = state.handle_request(&[json!("watch-list")]);
    list[0]["roots"]
        .as_array()
        .unwrap()
        .iter()
        .any(|watched| watched.as_str().map(Path::new) == Some(root))
}

fn poll_until(
    state: &mut ProtocolState,
    what: &str,
    mut done: impl FnMut(&mut ProtocolState) -> bool,
) {
    wait_until(what, || {
        let errors = state.poll_runtime_activity();
        assert!(errors.is_empty(), "poll errors: {errors:?}");
        done(state)
    });
}

fn assert_retained_past_idle_reap(state: &mut ProtocolState, root: &Path) {
    let deadline = Instant::now() + IDLE_REAP_AGE + Duration::from_millis(500);
    while Instant::now() < deadline {
        let errors = state.poll_runtime_activity();
        assert!(errors.is_empty(), "poll errors: {errors:?}");
        assert!(
            is_watched(state, root),
            "root should remain watched while it has a subscriber"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}
