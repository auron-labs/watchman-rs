use std::env;
use std::path::PathBuf;

use crate::protocol::ProtocolError;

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

impl Config {
    pub fn from_env() -> Result<Self, ProtocolError> {
        let backend = match env::var("UNISON_FSMONITOR_BACKEND").ok().as_deref() {
            None | Some("auto") => BackendMode::Auto,
            Some("watchman") => BackendMode::Watchman,
            Some("notify") => BackendMode::Notify,
            Some(_) => return Err(ProtocolError::InvalidState),
        };
        Ok(Self {
            backend,
            watchman: env::var_os("UNISON_FSMONITOR_WATCHMAN").map(PathBuf::from),
        })
    }
}
