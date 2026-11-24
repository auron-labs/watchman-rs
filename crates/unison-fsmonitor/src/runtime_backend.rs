use std::env;
use std::ffi::OsString;
use std::path::PathBuf;

use crate::backend::{Backend, BackendWatch, TaggedBackendEvent, backend_error};
use crate::event_queue::FIRST_GENERATION;
use crate::notify_backend::NotifyBackend;
use crate::protocol::ProtocolError;
use crate::watchman_backend::{ConnectError, RecoveryLimits, WatchmanBackend};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BackendMode {
    Auto,
    Watchman,
    Notify,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Config {
    backend: BackendMode,
    watchman: Option<PathBuf>,
}

#[derive(Debug, thiserror::Error, Eq, PartialEq)]
pub enum ConfigError {
    #[error("UNISON_FSMONITOR_BACKEND must be auto, watchman or notify, not {0:?}")]
    UnknownBackend(OsString),
}

impl Config {
    fn from_env() -> Result<Self, ConfigError> {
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

/// Delays backend selection until the first physical watch. Once selected it
/// is retained for the process lifetime: runtime failures never hot-switch a
/// monitor from Watchman to native notifications or vice versa.
pub struct RuntimeBackend {
    config: Config,
    selected: Option<SelectedBackend>,
}

enum SelectedBackend {
    Notify(NotifyBackend),
    Watchman(WatchmanBackend),
}

impl RuntimeBackend {
    /// Read the backend choice from `UNISON_FSMONITOR_BACKEND` and the
    /// Watchman CLI path from `UNISON_FSMONITOR_WATCHMAN`.
    pub fn from_env() -> Result<Self, ConfigError> {
        Ok(Self {
            config: Config::from_env()?,
            selected: None,
        })
    }

    async fn select(&mut self) -> Result<&mut SelectedBackend, ProtocolError> {
        let selected = match self.selected.take() {
            Some(selected) => selected,
            None => self.choose().await?,
        };
        Ok(self.selected.insert(selected))
    }

    async fn choose(&self) -> Result<SelectedBackend, ProtocolError> {
        let notify = || SelectedBackend::Notify(NotifyBackend::default());
        match self.config.backend {
            BackendMode::Notify => {
                tracing::debug!("selected forced native backend");
                Ok(notify())
            }
            BackendMode::Watchman => {
                tracing::debug!("selected forced Watchman backend");
                let backend = connect_watchman(&self.config)
                    .await
                    .map_err(backend_error("connect to Watchman"))?;
                Ok(SelectedBackend::Watchman(backend))
            }
            BackendMode::Auto => match connect_watchman(&self.config).await {
                Ok(backend) => {
                    tracing::debug!("selected Watchman backend");
                    Ok(SelectedBackend::Watchman(backend))
                }
                Err(error) => {
                    tracing::debug!(
                        %error,
                        "Watchman unavailable before activation; selected native backend"
                    );
                    Ok(notify())
                }
            },
        }
    }
}

impl Backend for RuntimeBackend {
    fn event_generation(&self) -> u64 {
        match self.selected.as_ref() {
            Some(SelectedBackend::Notify(backend)) => backend.event_generation(),
            Some(SelectedBackend::Watchman(backend)) => backend.event_generation(),
            // Nothing has been produced before a backend exists.
            None => FIRST_GENERATION,
        }
    }

    async fn next_event(&mut self) -> Option<TaggedBackendEvent> {
        match self.selected.as_mut() {
            Some(SelectedBackend::Notify(backend)) => backend.next_event().await,
            Some(SelectedBackend::Watchman(backend)) => backend.next_event().await,
            // There can be no backend events before `START` selects one. Keep
            // this branch pending without allocating a watcher for VERSION.
            None => std::future::pending().await,
        }
    }

    async fn watch(&mut self, path: PathBuf) -> Result<BackendWatch, ProtocolError> {
        match self.select().await? {
            SelectedBackend::Notify(backend) => backend.watch(path).await,
            SelectedBackend::Watchman(backend) => backend.watch(path).await,
        }
    }

    async fn unwatch(&mut self, watch: BackendWatch) -> Result<(), ProtocolError> {
        match self.selected.as_mut() {
            Some(SelectedBackend::Notify(backend)) => backend.unwatch(watch).await,
            Some(SelectedBackend::Watchman(backend)) => backend.unwatch(watch).await,
            None => Ok(()),
        }
    }

    async fn shutdown(&mut self) -> Result<(), ProtocolError> {
        match self.selected.as_mut() {
            Some(SelectedBackend::Notify(backend)) => backend.shutdown().await,
            Some(SelectedBackend::Watchman(backend)) => backend.shutdown().await,
            None => Ok(()),
        }
    }
}

async fn connect_watchman(config: &Config) -> Result<WatchmanBackend, ConnectError> {
    let mut connector = watchman_client::Connector::new();
    if let Some(cli) = config.watchman.clone().or_else(sibling_watchman) {
        connector = connector.watchman_cli_path(cli);
    }
    WatchmanBackend::connect(connector, RecoveryLimits::default()).await
}

fn sibling_watchman() -> Option<PathBuf> {
    let executable = env::current_exe().ok()?;
    let sibling = executable
        .parent()?
        .join(format!("watchman{}", std::env::consts::EXE_SUFFIX));
    sibling.is_file().then_some(sibling)
}
