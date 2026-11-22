use std::env;
use std::ffi::OsString;
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BackendMode {
    Auto,
    Watchman,
    Notify,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Config {
    pub backend: BackendMode,
    pub watchman: Option<PathBuf>,
}

#[derive(Debug, thiserror::Error, Eq, PartialEq)]
pub enum ConfigError {
    #[error("UNISON_FSMONITOR_BACKEND must be auto, watchman or notify, not {0:?}")]
    UnknownBackend(OsString),
}

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        let backend = match env::var_os("UNISON_FSMONITOR_BACKEND") {
            None => BackendMode::Auto,
            Some(value) => match value.to_str() {
                Some("auto") => BackendMode::Auto,
                Some("watchman") => BackendMode::Watchman,
                Some("notify") => BackendMode::Notify,
                _ => return Err(ConfigError::UnknownBackend(value)),
            },
        };
        Ok(Self {
            backend,
            watchman: env::var_os("UNISON_FSMONITOR_WATCHMAN").map(PathBuf::from),
        })
    }
}
