use std::path::PathBuf;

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

/// Backend operations are synchronous at the ownership boundary. Backends
/// deliver events separately to the process task, which keeps protocol state
/// and stdout owned by one task.
pub trait Backend: Send {
    fn watch(&mut self, request: WatchRequest) -> Result<BackendWatch, ProtocolError>;
    fn unwatch(&mut self, watch: BackendWatch) -> Result<(), ProtocolError>;
    fn shutdown(&mut self) -> Result<(), ProtocolError>;
}
