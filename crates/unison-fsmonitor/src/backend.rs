use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::protocol::ProtocolError;

/// A watch handle valid only for the backend that issued it.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct BackendWatch(pub u64);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WatchRequest {
    pub logical_id: u64,
    /// Generation of the replica registering this watch. Generations let
    /// consumers identify a replica's current incarnation; late events from
    /// an older incarnation are rejected after `RESET`/`START` replacement.
    pub generation: u64,
    pub path: PathBuf,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BackendEvent {
    Changed(PathBuf),
    RescanRequired(PathBuf),
    Failed,
}

/// One event delivered through a backend's bounded callback channel.
///
/// `watch` identifies the physical watch that produced the event, so the
/// monitor can reject late events whose watch has already been removed.
/// `None` marks a backend-global signal (terminal failure or callback-channel
/// overflow) that must never be dropped.
///
/// `generation` is a monotonically increasing sequence assigned by the
/// backend when the event was produced. Owners joining a shared physical
/// watch record the backend's current generation so deliveries produced
/// before their membership can be rejected for them while remaining valid
/// for older owners.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TaggedBackendEvent {
    pub watch: Option<BackendWatch>,
    pub generation: u64,
    pub event: BackendEvent,
}

/// The process task owns protocol state and stdout; it pulls events through
/// `next_event` while commands call the other operations.
#[expect(async_fn_in_trait)]
pub trait Backend: Send {
    async fn watch(&mut self, request: WatchRequest) -> Result<BackendWatch, ProtocolError>;
    async fn unwatch(&mut self, watch: BackendWatch) -> Result<(), ProtocolError>;
    async fn shutdown(&mut self) -> Result<(), ProtocolError>;
    /// The backend's current event-generation counter: every delivered event
    /// carries a `generation` at or below this value. Used to record what a
    /// newly joined owner may still receive.
    fn event_generation(&self) -> u64;
    /// The next event, or `None` once the event source has stopped.
    async fn next_event(&mut self) -> Option<TaggedBackendEvent>;
}

/// The nearest ancestor of `path`, itself included, that is a directory.
pub(crate) fn nearest_existing_dir(path: &Path) -> Option<&Path> {
    path.ancestors().find(|ancestor| ancestor.is_dir())
}

/// Maps a backend failure to the generic error the peer sees, keeping the
/// cause in the log.
pub(crate) fn backend_error<E: Display>(
    operation: &'static str,
) -> impl FnOnce(E) -> ProtocolError {
    move |error| {
        tracing::warn!(%error, operation, "backend operation failed");
        ProtocolError::Backend
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BackendLimits {
    pub max_pending_paths: usize,
    /// Reconnect back-off schedule: one attempt per entry before a backend
    /// reports terminal failure.
    pub recovery_delays: Vec<Duration>,
    /// Bound on each reconnect's connect-plus-version probe.
    pub recovery_connect_timeout: Duration,
}

impl Default for BackendLimits {
    fn default() -> Self {
        Self {
            max_pending_paths: 4_096,
            recovery_delays: vec![
                Duration::from_millis(100),
                Duration::from_millis(500),
                Duration::from_secs(2),
            ],
            recovery_connect_timeout: Duration::from_secs(2),
        }
    }
}
