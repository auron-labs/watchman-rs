/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::ffi::OsString;
use std::io;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, RwLock};

use crate::sync;
use serde_json::{Map, Value};

/// VCS metadata directories: the default `ignore_vcs`, and the directories
/// `audit` excludes from its comparison.
pub const VCS_DIRS: [&str; 4] = [".git", ".svn", ".hg", ".jj"];

pub const DEFAULT_ROOT_FILES: &[&str] = &[".watchmanconfig", ".hg", ".git", ".svn"];

#[derive(Clone, Debug, Eq, PartialEq)]
struct EnvSignature {
    watchman_config_file: Option<OsString>,
}

#[derive(Clone, Debug, Default)]
struct GlobalConfigState {
    signature: Option<EnvSignature>,
    config_file_path: Option<PathBuf>,
    config: Map<String, Value>,
}

static GLOBAL_CONFIG: LazyLock<RwLock<GlobalConfigState>> = LazyLock::new(Default::default);

#[derive(Clone, Debug)]
pub struct ComputedRootFiles {
    pub enforcing: bool,
    pub root_files: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Configuration {
    local: Option<Map<String, Value>>,
}

impl Configuration {
    pub fn global() -> io::Result<Self> {
        ensure_global_config_loaded()?;
        Ok(Self::default())
    }

    pub fn for_root(root: &Path) -> io::Result<Self> {
        ensure_global_config_loaded()?;
        Ok(Self {
            local: load_optional_root_config_object(&root.join(".watchmanconfig"))?,
        })
    }

    pub fn global_config_file_path(&self) -> io::Result<Option<PathBuf>> {
        ensure_global_config_loaded()?;
        Ok(sync::read(&GLOBAL_CONFIG).config_file_path.clone())
    }

    pub fn get(&self, name: &str) -> io::Result<Option<Value>> {
        ensure_global_config_loaded()?;
        if let Some(local) = self.local.as_ref().and_then(|local| local.get(name)) {
            return Ok(Some(local.clone()));
        }
        Ok(sync::read(&GLOBAL_CONFIG).config.get(name).cloned())
    }

    pub fn has_local(&self, name: &str) -> bool {
        self.local
            .as_ref()
            .is_some_and(|local| local.contains_key(name))
    }

    pub fn has_global(&self, name: &str) -> io::Result<bool> {
        ensure_global_config_loaded()?;
        Ok(sync::read(&GLOBAL_CONFIG).config.contains_key(name))
    }

    pub fn local_object(&self) -> Option<Value> {
        self.local
            .as_ref()
            .map(|local| Value::Object(local.clone()))
    }

    /// Reads `name` through `extract`, which returns `None` when the stored
    /// value is not of the `expected` JSON type.
    fn get_typed<T>(
        &self,
        name: &str,
        expected: &str,
        extract: impl FnOnce(&Value) -> Option<T>,
    ) -> io::Result<Option<T>> {
        self.get(name)?
            .map(|value| extract(&value).ok_or_else(|| type_error(name, expected)))
            .transpose()
    }

    pub fn get_string(&self, name: &str, default: &str) -> io::Result<String> {
        Ok(self
            .get_typed(name, "a string", |value| {
                value.as_str().map(ToOwned::to_owned)
            })?
            .unwrap_or_else(|| default.to_string()))
    }

    pub fn get_int(&self, name: &str, default: i64) -> io::Result<i64> {
        Ok(self
            .get_typed(name, "an integer", Value::as_i64)?
            .unwrap_or(default))
    }

    pub fn get_u64(&self, name: &str, default: u64) -> io::Result<u64> {
        Ok(self
            .get_typed(name, "a non-negative integer", Value::as_u64)?
            .unwrap_or(default))
    }

    pub fn get_usize(&self, name: &str, default: usize) -> io::Result<usize> {
        Ok(self
            .get_typed(name, "a non-negative integer", |value| {
                usize::try_from(value.as_u64()?).ok()
            })?
            .unwrap_or(default))
    }

    /// Picks the key to read for a setting that has a legacy spelling. The
    /// primary key wins when set locally, or when set globally and the root
    /// does not set the legacy key. Reading the returned key keeps type errors
    /// naming the key the user actually set.
    pub fn key_with_legacy_fallback<'a>(
        &self,
        primary: &'a str,
        legacy: &'a str,
    ) -> io::Result<&'a str> {
        if self.has_local(primary) || (!self.has_local(legacy) && self.has_global(primary)?) {
            Ok(primary)
        } else {
            Ok(legacy)
        }
    }

    pub fn get_bool(&self, name: &str, default: bool) -> io::Result<bool> {
        Ok(self
            .get_typed(name, "a boolean", Value::as_bool)?
            .unwrap_or(default))
    }

    pub fn get_object(&self, name: &str) -> io::Result<Option<Map<String, Value>>> {
        self.get_typed(name, "an object", |value| value.as_object().cloned())
    }

    pub fn get_double(&self, name: &str, default: f64) -> io::Result<f64> {
        Ok(self
            .get_typed(name, "a number", Value::as_f64)?
            .unwrap_or(default))
    }

    pub fn get_string_array(&self, name: &str) -> io::Result<Option<Vec<String>>> {
        self.get_typed(name, "an array of strings", |value| {
            value
                .as_array()?
                .iter()
                .map(|item| item.as_str().map(ToOwned::to_owned))
                .collect()
        })
    }

    pub fn compute_root_files(&self) -> io::Result<ComputedRootFiles> {
        let mut enforcing = self.get_bool("enforce_root_files", false)?;

        if let Some(mut root_files) = self.get_string_array("root_files")? {
            prepend_watchmanconfig(&mut root_files);
            return Ok(ComputedRootFiles {
                enforcing,
                root_files,
            });
        }

        if let Some(mut root_files) = self.get_string_array("root_restrict_files")? {
            prepend_watchmanconfig(&mut root_files);
            enforcing = true;
            return Ok(ComputedRootFiles {
                enforcing,
                root_files,
            });
        }

        Ok(ComputedRootFiles {
            enforcing,
            root_files: DEFAULT_ROOT_FILES
                .iter()
                .map(|name| (*name).to_string())
                .collect(),
        })
    }
}

pub fn reload_global_config() -> io::Result<()> {
    let signature = current_signature();
    let loaded = load_system_config()?;
    *sync::write(&GLOBAL_CONFIG) = GlobalConfigState {
        signature: Some(signature),
        ..loaded
    };
    Ok(())
}

/// Initializes global configuration for a daemon process.
///
/// Watchman reports malformed selected global configuration at startup but
/// continues with an empty global configuration. Explicit reloads remain
/// strict so a malformed replacement leaves the active configuration intact.
pub fn initialize_global_config_for_daemon() -> io::Result<Option<io::Error>> {
    match ensure_global_config_loaded() {
        Ok(()) => Ok(None),
        Err(err) if err.kind() == ErrorKind::InvalidData => {
            let mut state = sync::write(&GLOBAL_CONFIG);
            state.signature = Some(current_signature());
            state.config_file_path = None;
            state.config = Map::new();
            Ok(Some(err))
        }
        Err(err) => Err(err),
    }
}

fn default_global_config_path() -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from("C:/ProgramData/facebook/watchman.json")
    }

    #[cfg(not(windows))]
    {
        PathBuf::from("/etc/watchman.json")
    }
}

fn ensure_global_config_loaded() -> io::Result<()> {
    let signature = current_signature();
    let reload_needed = {
        let state = sync::read(&GLOBAL_CONFIG);
        state.signature.as_ref() != Some(&signature)
    };
    if reload_needed {
        reload_global_config()?;
    }
    Ok(())
}

fn current_signature() -> EnvSignature {
    EnvSignature {
        watchman_config_file: std::env::var_os("WATCHMAN_CONFIG_FILE"),
    }
}

/// Reads the selected global config file. The result carries no signature.
fn load_system_config() -> io::Result<GlobalConfigState> {
    let config_path = std::env::var_os("WATCHMAN_CONFIG_FILE")
        .filter(|value| !value.is_empty())
        .map_or_else(default_global_config_path, PathBuf::from);

    Ok(
        match load_optional_config_object(&config_path, &config_path.display().to_string())? {
            Some(config) => GlobalConfigState {
                config_file_path: Some(config_path),
                config,
                ..Default::default()
            },
            None => GlobalConfigState::default(),
        },
    )
}

fn load_optional_config_object(path: &Path, label: &str) -> io::Result<Option<Map<String, Value>>> {
    let Some(raw) = read_optional_config(path, label)? else {
        return Ok(None);
    };

    parse_config_object(&raw, label).map(Some)
}

fn load_optional_root_config_object(path: &Path) -> io::Result<Option<Map<String, Value>>> {
    let Some(raw) = read_optional_config(path, ".watchmanconfig")? else {
        return Ok(None);
    };

    // The pinned Watchman 4.9 accepts a root whose `.watchmanconfig` is not
    // valid JSON (for example trailing commas) and applies no local settings,
    // so a syntax error is ignored here while a valid non-object is rejected.
    let Ok(parsed) = serde_json::from_str(&raw) else {
        return Ok(None);
    };
    config_object(parsed, ".watchmanconfig").map(Some)
}

fn read_optional_config(path: &Path, label: &str) -> io::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(raw) => Ok(Some(raw)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(io::Error::new(
            err.kind(),
            format!("failed to load {label}: {err}"),
        )),
    }
}

fn parse_config_object(raw: &str, label: &str) -> io::Result<Map<String, Value>> {
    let parsed: Value = serde_json::from_str(raw).map_err(|err| {
        io::Error::new(
            ErrorKind::InvalidData,
            format!("failed to parse json from {label}: {err}"),
        )
    })?;
    config_object(parsed, label)
}

fn config_object(parsed: Value, label: &str) -> io::Result<Map<String, Value>> {
    match parsed {
        Value::Object(object) => Ok(object),
        _ => Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("config {label} must be a JSON object"),
        )),
    }
}

fn prepend_watchmanconfig(root_files: &mut Vec<String>) {
    if root_files
        .first()
        .is_some_and(|name| name == ".watchmanconfig")
    {
        return;
    }

    root_files.retain(|name| name != ".watchmanconfig");
    root_files.insert(0, ".watchmanconfig".to_string());
}

pub(crate) fn type_error(name: &str, expected: &str) -> io::Error {
    io::Error::new(
        ErrorKind::InvalidData,
        format!("Expected config value {name} to be {expected}"),
    )
}

#[cfg(all(test, unix))]
impl Configuration {
    pub(crate) fn from_local(local: Map<String, Value>) -> Self {
        Self { local: Some(local) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{EnvVarGuard, env_lock, tempdir};

    fn root_config(contents: &str) -> (tempfile::TempDir, Configuration) {
        let dir = tempdir();
        std::fs::write(dir.path().join(".watchmanconfig"), contents).unwrap();
        let config = Configuration::for_root(dir.path()).unwrap();
        (dir, config)
    }

    #[test]
    fn unsigned_getters_reject_negative_and_fractional_values_and_keep_large_ones() {
        let _env = env_lock();
        let _no_global = EnvVarGuard::set("WATCHMAN_CONFIG_FILE", "/nonexistent/watchman.json");
        let (_dir, config) = root_config(
            r#"{"negative": -1, "fraction": 1.5, "huge": 18446744073709551615, "ok": 7}"#,
        );

        for name in ["negative", "fraction"] {
            for err in [
                config.get_u64(name, 0).unwrap_err(),
                config.get_usize(name, 0).unwrap_err(),
            ] {
                assert_eq!(
                    err.to_string(),
                    format!("Expected config value {name} to be a non-negative integer")
                );
            }
        }
        assert_eq!(config.get_u64("huge", 0).unwrap(), u64::MAX);
        assert_eq!(config.get_usize("ok", 0).unwrap(), 7);
        assert_eq!(config.get_u64("missing", 3).unwrap(), 3);
    }

    #[test]
    fn legacy_spelling_is_read_only_when_the_root_sets_just_it() {
        let _env = env_lock();
        let _no_global = EnvVarGuard::set("WATCHMAN_CONFIG_FILE", "/nonexistent/watchman.json");

        let (_dir, legacy_only) = root_config(r#"{"gc_age": 10}"#);
        assert_eq!(
            legacy_only
                .key_with_legacy_fallback("gc_age_seconds", "gc_age")
                .unwrap(),
            "gc_age"
        );

        let (_dir, both) = root_config(r#"{"gc_age": 10, "gc_age_seconds": 20}"#);
        assert_eq!(
            both.key_with_legacy_fallback("gc_age_seconds", "gc_age")
                .unwrap(),
            "gc_age_seconds"
        );
    }
}
