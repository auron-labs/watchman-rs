use std::fmt::Display;
use std::path::{Path, PathBuf};

use crate::protocol::ProtocolError;

/// A watch handle valid only for the backend that issued it.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct BackendWatch(pub u64);

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BackendEvent {
    Changed(PathBuf),
    RescanRequired(PathBuf),
    Failed,
}

/// One event delivered through a backend's bounded callback channel.
///
/// `watch` identifies the physical watch that produced the event. `None`
/// marks a backend-global signal (terminal failure, callback-channel overflow
/// or recovery rescan) that must never be dropped.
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

#[expect(async_fn_in_trait)]
pub trait Backend: Send {
    async fn watch(&mut self, path: PathBuf) -> Result<BackendWatch, ProtocolError>;
    async fn unwatch(&mut self, watch: BackendWatch) -> Result<(), ProtocolError>;
    async fn shutdown(&mut self) -> Result<(), ProtocolError>;
    /// The backend's current event-generation counter: every delivered event
    /// carries a `generation` at or below this value. Used to record what a
    /// newly joined owner may still receive.
    fn event_generation(&self) -> u64;
    /// The next live event, or `None` once the event source has stopped.
    /// Dropping the future loses nothing; the next call resumes.
    async fn next_event(&mut self) -> Option<TaggedBackendEvent>;
}

/// Hands out 1, 2, 3, ... for watch handles and logical watch ids.
#[derive(Debug)]
pub(crate) struct Sequence(u64);

impl Sequence {
    pub(crate) fn new() -> Self {
        Self(1)
    }

    pub(crate) fn allocate(&mut self) -> u64 {
        let id = self.0;
        self.0 = id.saturating_add(1);
        id
    }
}

pub(crate) fn nearest_existing_dir(path: &Path) -> Option<&Path> {
    path.ancestors().find(|ancestor| ancestor.is_dir())
}

pub(crate) fn backend_error<E: Display>(
    operation: &'static str,
) -> impl FnOnce(E) -> ProtocolError {
    move |error| {
        tracing::warn!(%error, operation, "backend operation failed");
        ProtocolError::Backend
    }
}
