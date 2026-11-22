use std::path::PathBuf;

use crate::backend::{Backend, BackendLimits, BackendWatch, TaggedBackendEvent, WatchRequest};
use crate::config::{BackendMode, Config};
use crate::notify_backend::NotifyBackend;
use crate::protocol::ProtocolError;
use crate::watchman_backend::WatchmanBackend;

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
    pub fn new(config: Config) -> Self {
        Self {
            config,
            selected: None,
        }
    }

    async fn select(&mut self) -> Result<&mut SelectedBackend, ProtocolError> {
        let selected = if let Some(selected) = self.selected.take() {
            selected
        } else {
            let limits = BackendLimits::default();
            let notify = || SelectedBackend::Notify(NotifyBackend::default());
            let selected = match self.config.backend {
                BackendMode::Notify => {
                    tracing::debug!("selected forced native backend");
                    notify()
                }
                BackendMode::Watchman => {
                    tracing::debug!("selected forced Watchman backend");
                    SelectedBackend::Watchman(connect_watchman(&self.config, limits).await?)
                }
                BackendMode::Auto => {
                    if let Ok(backend) = connect_watchman(&self.config, limits).await {
                        tracing::debug!("selected Watchman backend");
                        SelectedBackend::Watchman(backend)
                    } else {
                        tracing::debug!(
                            "Watchman unavailable before activation; selected native backend"
                        );
                        notify()
                    }
                }
            };
            selected
        };
        Ok(self.selected.insert(selected))
    }
}

impl Backend for RuntimeBackend {
    fn event_generation(&self) -> u64 {
        match self.selected.as_ref() {
            Some(SelectedBackend::Notify(backend)) => backend.event_generation(),
            Some(SelectedBackend::Watchman(backend)) => backend.event_generation(),
            None => 0,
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

    async fn watch(&mut self, request: WatchRequest) -> Result<BackendWatch, ProtocolError> {
        match self.select().await? {
            SelectedBackend::Notify(backend) => backend.watch(request).await,
            SelectedBackend::Watchman(backend) => backend.watch(request).await,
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

async fn connect_watchman(
    config: &Config,
    limits: BackendLimits,
) -> Result<WatchmanBackend, ProtocolError> {
    let connector = if let Some(path) = &config.watchman {
        watchman_client::Connector::new().watchman_cli_path(path)
    } else if let Some(sibling) = sibling_watchman() {
        watchman_client::Connector::new().watchman_cli_path(sibling)
    } else {
        watchman_client::Connector::new()
    };
    WatchmanBackend::connect(connector, limits).await
}

fn sibling_watchman() -> Option<PathBuf> {
    let executable = std::env::current_exe().ok()?;
    let sibling = executable.parent()?.join(if cfg!(windows) {
        "watchman.exe"
    } else {
        "watchman"
    });
    sibling.is_file().then_some(sibling)
}
