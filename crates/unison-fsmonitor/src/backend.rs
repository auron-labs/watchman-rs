use std::path::PathBuf;

use crate::protocol::ProtocolError;

/// An opaque backend-owned watch handle. It is only valid for the backend that
/// created it and must be passed back unchanged for cleanup.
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
    WatchFailed(PathBuf),
    Failed,
}

/// One event delivered through a backend's bounded callback channel.
///
/// `watch` identifies the physical watch that produced the event, so the
/// monitor can reject late events whose watch has already been removed.
/// `None` marks a backend-global signal (terminal failure or callback-channel
/// overflow) that must never be dropped.
pub type TaggedBackendEvent = (Option<BackendWatch>, BackendEvent);

/// Backend operations may perform asynchronous I/O. Backends deliver events
/// separately to the process task, which owns protocol state and stdout.
#[allow(async_fn_in_trait)]
pub trait Backend: Send {
    async fn watch(&mut self, request: WatchRequest) -> Result<BackendWatch, ProtocolError>;
    async fn unwatch(&mut self, watch: BackendWatch) -> Result<(), ProtocolError>;
    async fn shutdown(&mut self) -> Result<(), ProtocolError>;
}

/// Runtime bounds that can be reduced in deterministic tests.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BackendLimits {
    pub callback_channel_capacity: usize,
    pub max_pending_paths: usize,
}

impl Default for BackendLimits {
    fn default() -> Self {
        Self {
            callback_channel_capacity: 256,
            max_pending_paths: 4_096,
        }
    }
}
