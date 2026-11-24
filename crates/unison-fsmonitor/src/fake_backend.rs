//! Deterministic backend for the monitor's unit tests.

use std::path::PathBuf;

use crate::backend::{Backend, BackendEvent, BackendWatch, TaggedBackendEvent};
use crate::event_queue::WatchSet;
use crate::protocol::ProtocolError;

#[derive(Debug, Eq, PartialEq)]
pub enum Operation {
    Watch(PathBuf, BackendWatch),
    Unwatch(BackendWatch),
    Shutdown,
}

/// Records watch operations and delivers injected events through the same
/// queue as the real backends.
pub struct FakeBackend {
    watches: WatchSet<()>,
    operations: Vec<Operation>,
}

impl FakeBackend {
    pub fn emit_for(&self, watch: BackendWatch, event: BackendEvent) {
        assert!(
            self.watches.sink().send(Some(watch), event),
            "queue consumer is alive"
        );
    }

    pub fn operations(&self) -> &[Operation] {
        &self.operations
    }

    /// Watches the backend has been asked to open and not yet to close.
    pub fn open_watches(&self) -> usize {
        let count =
            |wanted: fn(&Operation) -> bool| self.operations.iter().filter(|op| wanted(op)).count();
        count(|op| matches!(op, Operation::Watch(..)))
            - count(|op| matches!(op, Operation::Unwatch(_)))
    }
}

impl Default for FakeBackend {
    fn default() -> Self {
        Self {
            watches: WatchSet::new(),
            operations: Vec::new(),
        }
    }
}

#[expect(
    clippy::unused_async_trait_impl,
    reason = "Backend trait methods are async; this backend completes synchronously"
)]
impl Backend for FakeBackend {
    fn event_generation(&self) -> u64 {
        self.watches.generation()
    }

    async fn next_event(&mut self) -> Option<TaggedBackendEvent> {
        self.watches.next().await
    }

    async fn watch(&mut self, path: PathBuf) -> Result<BackendWatch, ProtocolError> {
        let handle = self.watches.allocate();
        self.watches.insert(handle, ());
        self.operations.push(Operation::Watch(path, handle));
        Ok(handle)
    }

    async fn unwatch(&mut self, watch: BackendWatch) -> Result<(), ProtocolError> {
        self.watches.remove(watch);
        self.operations.push(Operation::Unwatch(watch));
        Ok(())
    }

    async fn shutdown(&mut self) -> Result<(), ProtocolError> {
        self.operations.push(Operation::Shutdown);
        Ok(())
    }
}
