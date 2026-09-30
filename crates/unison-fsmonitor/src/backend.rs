use std::path::PathBuf;
use std::time::Duration;

use crate::protocol::ProtocolError;

/// An opaque backend-owned watch handle. It is only valid for the backend that
/// created it and must be passed back unchanged for cleanup.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct BackendWatch(pub u64);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WatchRequest {
    pub logical_id: u64,
    pub path: PathBuf,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BackendEvent {
    Changed(PathBuf),
    RescanRequired(PathBuf),
    WatchFailed(PathBuf),
    Failed,
}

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
    /// Reconnect back-off schedule exhausted before a backend reports
    /// terminal failure.
    pub recovery_delays: [Duration; 3],
    /// Bounded number of reconnect attempts, capped at the length of
    /// `recovery_delays`.
    pub recovery_attempts: usize,
    /// Bound on each reconnect's connect-plus-version probe.
    pub recovery_connect_timeout: Duration,
}

impl Default for BackendLimits {
    fn default() -> Self {
        Self {
            callback_channel_capacity: 256,
            max_pending_paths: 4_096,
            recovery_delays: [
                Duration::from_millis(100),
                Duration::from_millis(500),
                Duration::from_secs(2),
            ],
            recovery_attempts: 3,
            recovery_connect_timeout: Duration::from_secs(2),
        }
    }
}
