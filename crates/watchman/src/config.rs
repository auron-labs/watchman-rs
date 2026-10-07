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
use std::sync::{OnceLock, RwLock};

use serde_json::{Map, Value};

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
        Ok(global_state()
            .read()
            .expect("global config lock poisoned")
            .config_file_path
            .clone())
    }

    pub fn get(&self, name: &str) -> io::Result<Option<Value>> {
        ensure_global_config_loaded()?;
        if let Some(local) = self.local.as_ref().and_then(|local| local.get(name)) {
            return Ok(Some(local.clone()));
        }
        Ok(global_state()
            .read()
            .expect("global config lock poisoned")
            .config
            .get(name)
            .cloned())
    }

    pub fn has_local(&self, name: &str) -> bool {
        self.local
            .as_ref()
            .is_some_and(|local| local.contains_key(name))
    }

    pub fn has_global(&self, name: &str) -> io::Result<bool> {
        ensure_global_config_loaded()?;
        Ok(global_state()
            .read()
            .expect("global config lock poisoned")
            .config
            .contains_key(name))
    }

    pub fn local_object(&self) -> Option<Value> {
        self.local
            .as_ref()
            .map(|local| Value::Object(local.clone()))
    }

    pub fn get_string(&self, name: &str, default: &str) -> io::Result<String> {
        match self.get(name)? {
            Some(value) => value
                .as_str()
                .map(ToOwned::to_owned)
                .ok_or_else(|| type_error(name, "a string")),
            None => Ok(default.to_string()),
        }
    }

    pub fn get_int(&self, name: &str, default: i64) -> io::Result<i64> {
        match self.get(name)? {
            Some(value) => value.as_i64().ok_or_else(|| type_error(name, "an integer")),
            None => Ok(default),
        }
    }

    pub fn get_bool(&self, name: &str, default: bool) -> io::Result<bool> {
        match self.get(name)? {
            Some(value) => value.as_bool().ok_or_else(|| type_error(name, "a boolean")),
            None => Ok(default),
        }
    }

    pub fn get_object(&self, name: &str) -> io::Result<Option<Map<String, Value>>> {
        let Some(value) = self.get(name)? else {
            return Ok(None);
        };
        let Some(object) = value.as_object() else {
            return Err(type_error(name, "an object"));
        };
        Ok(Some(object.clone()))
    }

    pub fn get_double(&self, name: &str, default: f64) -> io::Result<f64> {
        match self.get(name)? {
            Some(value) => value.as_f64().ok_or_else(|| type_error(name, "a number")),
            None => Ok(default),
        }
    }

    pub fn get_string_array(&self, name: &str) -> io::Result<Option<Vec<String>>> {
        let Some(value) = self.get(name)? else {
            return Ok(None);
        };
        let Some(values) = value.as_array() else {
            return Err(type_error(name, "an array of strings"));
        };
        let mut result = Vec::with_capacity(values.len());
        for value in values {
            let Some(value) = value.as_str() else {
                return Err(type_error(name, "an array of strings"));
            };
            result.push(value.to_string());
        }
        Ok(Some(result))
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
    let (config_file_path, config) = load_global_config_files()?;
    let mut state = global_state().write().expect("global config lock poisoned");
    state.signature = Some(signature);
    state.config_file_path = config_file_path;
    state.config = config;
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
            let mut state = global_state().write().expect("global config lock poisoned");
            state.signature = Some(current_signature());
            state.config_file_path = None;
            state.config = Map::new();
            Ok(Some(err))
        }
        Err(err) => Err(err),
    }
}

pub fn default_global_config_path() -> PathBuf {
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
        let state = global_state().read().expect("global config lock poisoned");
        state.signature.as_ref() != Some(&signature)
    };
    if reload_needed {
        reload_global_config()?;
    }
    Ok(())
}

fn global_state() -> &'static RwLock<GlobalConfigState> {
    static GLOBAL_CONFIG: OnceLock<RwLock<GlobalConfigState>> = OnceLock::new();
    GLOBAL_CONFIG.get_or_init(|| RwLock::new(GlobalConfigState::default()))
}

fn current_signature() -> EnvSignature {
    EnvSignature {
        watchman_config_file: std::env::var_os("WATCHMAN_CONFIG_FILE"),
    }
}

type LoadedGlobalConfig = (Option<PathBuf>, Map<String, Value>);

fn load_global_config_files() -> io::Result<LoadedGlobalConfig> {
    load_system_config()
}

fn load_system_config() -> io::Result<LoadedGlobalConfig> {
    let config_path = std::env::var_os("WATCHMAN_CONFIG_FILE")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(default_global_config_path);

    match load_optional_config_object(&config_path, &config_path.display().to_string())? {
        Some(config) => Ok((Some(config_path), config)),
        None => Ok((None, Map::new())),
    }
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

    let parsed: Value = match serde_json::from_str(&raw) {
        Ok(parsed) => parsed,
        Err(_) => return Ok(None),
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
    let Some(object) = parsed.as_object() else {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("config {label} must be a JSON object"),
        ));
    };
    Ok(object.clone())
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

fn type_error(name: &str, expected: &str) -> io::Error {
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
