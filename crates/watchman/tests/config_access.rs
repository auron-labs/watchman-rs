/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(test)]
use std::fs;
use std::path::PathBuf;

use watchman::config::{Configuration, reload_global_config};

mod common;

#[test]
fn global_config_does_not_load_unsupported_user_config() {
    let dir = common::tempdir();
    let root = common::subdir(&dir, "overlay-root");
    let home = common::subdir(&dir, "overlay-home");

    let system = root.join("watchman.json");
    fs::write(
        &system,
        concat!(
            "{\n",
            "  \"string_value\": \"system\",\n",
            "  \"int_value\": 1,\n",
            "  \"bool_value\": false\n",
            "}\n"
        ),
    )
    .unwrap();
    fs::write(
        home.join(".watchman.json"),
        concat!(
            "{\n",
            "  \"int_value\": 2,\n",
            "  \"bool_value\": true,\n",
            "  \"user_value\": \"present\"\n",
            "}\n"
        ),
    )
    .unwrap();

    common::with_global_config(Some(&system), Some(&home), || {
        reload_global_config().unwrap();
        let config = Configuration::global().unwrap();
        assert_eq!(config.get_string("string_value", "").unwrap(), "system");
        assert_eq!(config.get_int("int_value", 0).unwrap(), 1);
        assert!(!config.get_bool("bool_value", true).unwrap());
        assert_eq!(
            config.get_string("user_value", "missing").unwrap(),
            "missing"
        );
    });
}

#[test]
fn global_config_does_not_load_unsupported_default_fallback() {
    let dir = common::tempdir();
    let missing = dir.path().join("missing-config.json");
    let fallback = PathBuf::from(format!("{}.default", missing.display()));
    fs::write(&fallback, "{\n  \"unexpected\": true\n}\n").unwrap();

    common::with_global_config(Some(&missing), None, || {
        let config = Configuration::global().unwrap();
        assert!(!config.get_bool("unexpected", false).unwrap());
    });
}

#[test]
fn global_config_rejects_malformed_selected_file_without_fallback() {
    let dir = common::tempdir();
    let config_path = dir.path().join("malformed-config.json");
    let fallback = PathBuf::from(format!("{}.default", config_path.display()));
    fs::write(&config_path, "{\"root_files\":[\".git\",]}\n").unwrap();
    fs::write(&fallback, "{}\n").unwrap();

    let _state = common::env_lock();
    let _env = common::GlobalConfig::select(Some(&config_path), None);

    let err = reload_global_config().unwrap_err();
    assert!(
        err.to_string().contains("failed to parse json"),
        "selected malformed config should be reported: {err}"
    );
}

#[test]
fn malformed_selected_global_reload_retains_previous_configuration() {
    let dir = common::tempdir();
    let config_path = dir.path().join("malformed-reload-config.json");
    fs::write(&config_path, "{\"idle_reap_age_seconds\": 60}\n").unwrap();

    common::with_global_config(Some(&config_path), None, || {
        reload_global_config().unwrap();
        fs::write(&config_path, "{\"idle_reap_age_seconds\": 1,}\n").unwrap();

        let err = reload_global_config().unwrap_err();
        assert!(err.to_string().contains("failed to parse json"));
        assert_eq!(
            Configuration::global()
                .unwrap()
                .get_int("idle_reap_age_seconds", 0)
                .unwrap(),
            60,
            "a malformed reload must retain the previously loaded global configuration"
        );
    });
}

#[test]
fn malformed_root_local_config_is_ignored() {
    let dir = common::tempdir();
    let root = common::subdir(&dir, "malformed-root-local-config");
    fs::write(
        root.join(".watchmanconfig"),
        "{\"idle_reap_age_seconds\":7,}\n",
    )
    .unwrap();

    common::with_global_config(None, None, || {
        let config = Configuration::for_root(&root).unwrap();
        assert_eq!(config.local_object(), None);
        assert_eq!(config.get_int("idle_reap_age_seconds", 1).unwrap(), 1);
    });
}

#[test]
fn local_config_overrides_global_values() {
    let dir = common::tempdir();
    let root = common::subdir(&dir, "local-override");
    fs::write(
        root.join(".watchmanconfig"),
        "{\n  \"idle_reap_age_seconds\": 7,\n  \"enabled\": true\n}\n",
    )
    .unwrap();

    let system = dir.path().join("local-override-config.json");
    fs::write(
        &system,
        "{\n  \"idle_reap_age_seconds\": 1,\n  \"enabled\": false\n}\n",
    )
    .unwrap();

    common::with_global_config(Some(&system), None, || {
        let config = Configuration::for_root(&root).unwrap();
        assert_eq!(config.get_int("idle_reap_age_seconds", 0).unwrap(), 7);
        assert!(config.get_bool("enabled", false).unwrap());
    });
}

#[test]
fn typed_accessors_reject_type_mismatches() {
    let dir = common::tempdir();
    let system = dir.path().join("typed-errors.json");
    fs::write(
        &system,
        concat!(
            "{\n",
            "  \"string_value\": 1,\n",
            "  \"int_value\": \"bad\",\n",
            "  \"bool_value\": \"bad\"\n",
            "}\n"
        ),
    )
    .unwrap();

    common::with_global_config(Some(&system), None, || {
        let config = Configuration::global().unwrap();
        assert!(
            config
                .get_string("string_value", "")
                .unwrap_err()
                .to_string()
                .contains("string")
        );
        assert!(
            config
                .get_int("int_value", 0)
                .unwrap_err()
                .to_string()
                .contains("integer")
        );
        assert!(
            config
                .get_bool("bool_value", false)
                .unwrap_err()
                .to_string()
                .contains("boolean")
        );
    });
}

#[test]
fn compute_root_files_prepends_watchmanconfig_and_honors_legacy_fallback() {
    let dir = common::tempdir();
    let system = dir.path().join("root-files.json");
    fs::write(&system, "{\n  \"root_files\": [\".git\"]\n}\n").unwrap();

    common::with_global_config(Some(&system), None, || {
        let computed = Configuration::global()
            .unwrap()
            .compute_root_files()
            .unwrap();
        assert!(!computed.enforcing);
        assert_eq!(computed.root_files, vec![".watchmanconfig", ".git"]);
    });

    let legacy = dir.path().join("root-restrict-files.json");
    fs::write(&legacy, "{\n  \"root_restrict_files\": [\".hg\"]\n}\n").unwrap();

    common::with_global_config(Some(&legacy), None, || {
        let computed = Configuration::global()
            .unwrap()
            .compute_root_files()
            .unwrap();
        assert!(computed.enforcing);
        assert_eq!(computed.root_files, vec![".watchmanconfig", ".hg"]);
    });

    common::with_global_config(None, None, || {
        let computed = Configuration::global()
            .unwrap()
            .compute_root_files()
            .unwrap();
        assert!(!computed.enforcing);
        assert_eq!(
            computed.root_files,
            vec![".watchmanconfig", ".hg", ".git", ".svn"]
        );
    });
}
