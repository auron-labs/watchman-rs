/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;

pub mod common;

use serde_json::json;
use watchman::config::reload_global_config;
use watchman::fs_detect::detect_watchman_filesystem_type;
use watchman::protocol::ProtocolState;
use watchman::root::RootRegistry;
use watchman::watcher::WatcherOutcome;

#[test]
fn root_resolution_reuses_canonical_watch_identity() {
    with_env_locked(|| {
        let root = temp_path("reuse-root");
        fs::create_dir_all(&root).unwrap();

        let mut registry = RootRegistry::default();
        let first = registry.watch_path(&root).unwrap();
        let second = registry.watch_path(&root).unwrap();

        assert_eq!(first.canonical_path(), second.canonical_path());
        assert_eq!(
            registry.list_roots(),
            vec![fs::canonicalize(&root).unwrap()]
        );
    });
}

#[test]
fn root_resolution_watch_project_returns_relative_path() {
    with_env_locked(|| {
        let root = temp_path("project-root");
        let child = root.join("a/b/c");
        fs::create_dir_all(&child).unwrap();
        fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

        let mut registry = RootRegistry::default();
        let resolution = registry.watch_project_path(&child).unwrap();

        assert_eq!(
            resolution.root.canonical_path(),
            fs::canonicalize(&root).unwrap()
        );
        assert_eq!(resolution.relative_path, Some(PathBuf::from("a/b/c")));
        assert_eq!(
            registry.list_roots(),
            vec![fs::canonicalize(&root).unwrap()]
        );
    });
}

#[test]
fn root_resolution_direct_project_root_has_no_relative_path() {
    with_env_locked(|| {
        let root = temp_path("project-root-direct");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

        let mut registry = RootRegistry::default();
        let resolution = registry.watch_project_path(&root).unwrap();

        assert_eq!(
            resolution.root.canonical_path(),
            fs::canonicalize(&root).unwrap()
        );
        assert_eq!(resolution.relative_path, None);
    });
}

#[test]
fn protocol_watch_list_dedupes_mixed_watch_and_watch_project_calls() {
    with_env_locked(|| {
        let root = temp_path("protocol-mixed-root");
        let child = root.join("nested/dir");
        fs::create_dir_all(&child).unwrap();
        fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

        let mut state = ProtocolState::default();
        let watch = state.handle_request(&[json!("watch"), json!(root)], "/tmp/watchman.sock");
        let watch_project = state.handle_request(
            &[json!("watch-project"), json!(child)],
            "/tmp/watchman.sock",
        );
        let watch_list = state.handle_request(&[json!("watch-list")], "/tmp/watchman.sock");

        let watch_root = watch[0].get("watch").and_then(|v| v.as_str()).unwrap();
        let watch_project_root = watch_project[0]
            .get("watch")
            .and_then(|v| v.as_str())
            .unwrap();
        assert_eq!(watch_root, watch_project_root);
        assert_eq!(
            watch_project[0]
                .get("relative_path")
                .and_then(|v| v.as_str()),
            Some("nested/dir")
        );

        let roots = watch_list[0]
            .get("roots")
            .and_then(|v| v.as_array())
            .unwrap();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].as_str(), Some(watch_root));
    });
}

#[test]
fn protocol_watch_project_on_root_omits_relative_path() {
    with_env_locked(|| {
        let root = temp_path("protocol-direct-root");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

        let mut state = ProtocolState::default();
        let response =
            state.handle_request(&[json!("watch-project"), json!(root)], "/tmp/watchman.sock");

        assert_eq!(response.len(), 1);
        let payload = &response[0];
        assert!(payload.get("watch").and_then(|v| v.as_str()).is_some());
        assert!(payload.get("relative_path").is_none());
    });
}

#[test]
fn canceled_root_can_be_rewatched_via_watch_project() {
    with_env_locked(|| {
        let root = temp_path("canceled-project-root");
        let child = root.join("nested/dir");
        fs::create_dir_all(&child).unwrap();
        fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

        let mut registry = RootRegistry::default();
        let first = registry
            .watch_path_with_watcher(&root, platform_default_watcher())
            .unwrap();
        first.apply_watcher_outcome(WatcherOutcome::CancelRoot);

        let resolution = registry.watch_project_path(&child).unwrap();

        assert!(!resolution.root.is_canceled());
        assert_eq!(resolution.relative_path, Some(PathBuf::from("nested/dir")));
        assert_eq!(
            registry.list_roots(),
            vec![fs::canonicalize(&root).unwrap()]
        );
    });
}

#[test]
fn watch_path_with_watcher_preserves_direct_platform_override_for_internal_callers() {
    with_env_locked(|| {
        let root = temp_path("direct-watcher-override");
        fs::create_dir_all(&root).unwrap();

        let mut registry = RootRegistry::default();
        let watched = registry
            .watch_path_with_watcher(&root, platform_incompatible_watcher())
            .unwrap();

        assert_eq!(
            watched.canonical_path(),
            fs::canonicalize(&root).unwrap().as_path()
        );
        assert_eq!(watched.watcher(), platform_incompatible_watcher());
    });
}

#[test]
fn watcher_config_watch_uses_configured_root_watcher_selection() {
    with_env_locked(|| {
        for case in watcher_selection_cases() {
            let root = temp_path(&format!("watch-watcher-{}", case.name));
            fs::create_dir_all(&root).unwrap();
            fs::write(root.join(".watchmanconfig"), &case.config).unwrap();

            let mut state = ProtocolState::default();
            let response =
                state.handle_request(&[json!("watch"), json!(root)], "/tmp/watchman.sock");

            match case.expected_watcher {
                Some(expected) => {
                    let payload = &response[0];
                    assert!(
                        payload.get("error").is_none(),
                        "unexpected watch error for {}: {payload}",
                        case.name
                    );
                    assert_eq!(
                        payload.get("watcher").and_then(|value| value.as_str()),
                        Some(expected)
                    );

                    let watch_root = payload
                        .get("watch")
                        .and_then(|value| value.as_str())
                        .unwrap();
                    assert_selected_watcher(&mut state, watch_root, expected);
                }
                None => assert_watcher_error(
                    &response[0],
                    case.name,
                    case.expected_error.as_deref().unwrap(),
                ),
            }
        }
    });
}

#[test]
fn watcher_config_watch_project_uses_configured_root_watcher_selection() {
    with_env_locked(|| {
        for case in watcher_selection_cases() {
            let root = temp_path(&format!("watch-project-watcher-{}", case.name));
            let child = root.join("nested/dir");
            fs::create_dir_all(&child).unwrap();
            fs::write(root.join(".watchmanconfig"), &case.config).unwrap();

            let mut state = ProtocolState::default();
            let response = state.handle_request(
                &[json!("watch-project"), json!(child)],
                "/tmp/watchman.sock",
            );

            match case.expected_watcher {
                Some(expected) => {
                    let payload = &response[0];
                    assert!(
                        payload.get("error").is_none(),
                        "unexpected watch-project error for {}: {payload}",
                        case.name
                    );
                    assert_eq!(
                        payload.get("watcher").and_then(|value| value.as_str()),
                        Some(expected)
                    );
                    assert_eq!(
                        payload
                            .get("relative_path")
                            .and_then(|value| value.as_str()),
                        Some("nested/dir")
                    );

                    let watch_root = payload
                        .get("watch")
                        .and_then(|value| value.as_str())
                        .unwrap();
                    assert_selected_watcher(&mut state, watch_root, expected);
                }
                None => assert_watcher_error(
                    &response[0],
                    case.name,
                    case.expected_error.as_deref().unwrap(),
                ),
            }
        }
    });
}

#[test]
fn watch_path_rejects_illegal_filesystem_types_from_global_config() {
    with_env_locked(|| {
        let root = temp_path("illegal-fstype");
        fs::create_dir_all(&root).unwrap();

        let fstype = detect_watchman_filesystem_type(&root).unwrap();
        let config = temp_path("illegal-fstype-config.json");
        fs::write(
            &config,
            format!(
                "{{\n  \"illegal_fstypes\": [\"{}\"],\n  \"illegal_fstypes_advice\": \"use a local disk\"\n}}\n",
                fstype
            ),
        )
        .unwrap();

        let mut registry = RootRegistry::default();
        let err = with_watchman_config(&config, || registry.watch_path(&root).unwrap_err());
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
        assert!(
            err.to_string().contains("use a local disk"),
            "error should include configured advice text: {err}"
        );
    });
}

#[test]
fn watch_path_rejects_missing_enforced_root_markers() {
    with_env_locked(|| {
        let root = temp_path("restrict-root");
        fs::create_dir_all(&root).unwrap();

        let config = temp_path("restrict-config.json");
        fs::write(
            &config,
            "{\n  \"enforce_root_files\": true,\n  \"root_files\": [\".watchmanconfig\", \".hg\"]\n}\n",
        )
        .unwrap();

        let mut registry = RootRegistry::default();
        let err = with_watchman_config(&config, || registry.watch_path(&root).unwrap_err());
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
        assert_eq!(
            err.to_string(),
            "Your watchman administrator has configured watchman to prevent watching this path.  None of the files listed in global config root_files are present and enforce_root_files is set to true"
        );
    });
}

#[test]
fn watch_path_honors_legacy_root_restrict_files_fallback() {
    with_env_locked(|| {
        let root = temp_path("legacy-root-restrict");
        fs::create_dir_all(&root).unwrap();

        let config = temp_path("legacy-restrict-config.json");
        fs::write(
            &config,
            "{\n  \"enforce_root_files\": true,\n  \"root_restrict_files\": [\".watchmanconfig\", \".git\"]\n}\n",
        )
        .unwrap();

        let mut registry = RootRegistry::default();
        let err = with_watchman_config(&config, || registry.watch_path(&root).unwrap_err());
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
        assert_eq!(
            err.to_string(),
            "Your watchman administrator has configured watchman to prevent watching this path.  None of the files listed in global config root_files are present and enforce_root_files is set to true"
        );
    });
}

#[test]
fn watch_project_uses_configured_root_files_search_list() {
    with_env_locked(|| {
        let root = temp_path("configured-root-files-project");
        let child = root.join("nested/dir");
        fs::create_dir_all(&child).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();

        let config = temp_path("configured-root-files-project.json");
        fs::write(&config, "{\n  \"root_files\": [\".git\"]\n}\n").unwrap();

        let mut registry = RootRegistry::default();
        let resolution =
            with_watchman_config(&config, || registry.watch_project_path(&child).unwrap());

        assert_eq!(
            resolution.root.canonical_path(),
            fs::canonicalize(&root).unwrap()
        );
        assert_eq!(resolution.relative_path, Some(PathBuf::from("nested/dir")));
    });
}

#[test]
fn watch_path_prefers_local_legacy_gc_keys_over_global_modern_keys() {
    with_env_locked(|| {
        let root = temp_path("local-legacy-gc");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join(".watchmanconfig"),
            "{\n  \"gc_age\": 10,\n  \"gc_interval\": 20\n}\n",
        )
        .unwrap();

        let config = temp_path("local-legacy-gc.json");
        fs::write(
            &config,
            "{\n  \"gc_age_seconds\": 43200,\n  \"gc_interval_seconds\": 86400\n}\n",
        )
        .unwrap();

        let mut registry = RootRegistry::default();
        let watched = with_watchman_config(&config, || registry.watch_path(&root).unwrap());

        assert_eq!(watched.gc_age_seconds().unwrap(), 10);
        assert_eq!(watched.gc_interval_seconds().unwrap(), 20);
    });
}

fn temp_path(name: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!(
        "watchman-server-root-resolution-{}-{}",
        std::process::id(),
        name
    ));
    let _ = fs::remove_dir_all(&base);
    base
}

struct WatcherSelectionCase {
    name: &'static str,
    config: String,
    expected_watcher: Option<&'static str>,
    expected_error: Option<String>,
}

fn watcher_selection_cases() -> Vec<WatcherSelectionCase> {
    vec![
        WatcherSelectionCase {
            name: "absent",
            config: "{}\n".to_string(),
            expected_watcher: Some(platform_default_watcher()),
            expected_error: None,
        },
        WatcherSelectionCase {
            name: "auto",
            config: "{\n  \"watcher\": \"auto\"\n}\n".to_string(),
            expected_watcher: Some(platform_default_watcher()),
            expected_error: None,
        },
        WatcherSelectionCase {
            name: "supported",
            config: format!(
                "{{\n  \"watcher\": \"{}\"\n}}\n",
                platform_default_watcher()
            ),
            expected_watcher: Some(platform_default_watcher()),
            expected_error: None,
        },
        WatcherSelectionCase {
            name: "platform-incompatible",
            config: format!(
                "{{\n  \"watcher\": \"{}\"\n}}\n",
                platform_incompatible_watcher()
            ),
            expected_watcher: None,
            expected_error: Some(format!(
                "unsupported watcher backend `{}` on this platform",
                platform_incompatible_watcher()
            )),
        },
        WatcherSelectionCase {
            name: "unsupported",
            config: "{\n  \"watcher\": \"kqueue\"\n}\n".to_string(),
            expected_watcher: None,
            expected_error: Some("unsupported watcher backend `kqueue`".to_string()),
        },
    ]
}

fn platform_default_watcher() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "fsevents"
    }

    #[cfg(not(target_os = "macos"))]
    {
        "inotify"
    }
}

fn platform_incompatible_watcher() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "inotify"
    }

    #[cfg(not(target_os = "macos"))]
    {
        "fsevents"
    }
}

fn assert_selected_watcher(state: &mut ProtocolState, watch_root: &str, expected: &str) {
    let root_status = state.handle_request(
        &[json!("debug-root-status"), json!(watch_root)],
        "/tmp/watchman.sock",
    );
    assert_eq!(
        root_status[0]["root_status"]["watcher"].as_str(),
        Some(expected)
    );

    let watcher_info = state.handle_request(
        &[json!("debug-watcher-info"), json!(watch_root)],
        "/tmp/watchman.sock",
    );
    assert_eq!(
        watcher_info[0]["watcher-debug-info"]["watcher"].as_str(),
        Some(expected)
    );
}

fn assert_watcher_error(payload: &serde_json::Value, case_name: &str, expected_error: &str) {
    let error = payload
        .get("error")
        .and_then(|value| value.as_str())
        .unwrap_or_else(|| panic!("expected watcher selection error for {case_name}: {payload}"));
    assert!(
        error.contains(expected_error),
        "expected watcher error containing `{expected_error}` for {case_name}, got: {error}"
    );
}

fn with_watchman_config<T>(path: &PathBuf, f: impl FnOnce() -> T) -> T {
    let previous = std::env::var_os("WATCHMAN_CONFIG_FILE");
    std::env::set_var("WATCHMAN_CONFIG_FILE", path);
    reload_global_config().unwrap();
    let output = f();
    if let Some(value) = previous {
        std::env::set_var("WATCHMAN_CONFIG_FILE", value);
    } else {
        std::env::remove_var("WATCHMAN_CONFIG_FILE");
    }
    let _ = reload_global_config();
    output
}

fn with_env_locked<T>(f: impl FnOnce() -> T) -> T {
    let _guard = common::env_lock().lock().unwrap();
    f()
}
