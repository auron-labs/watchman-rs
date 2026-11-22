//! Deterministic backend for the monitor's unit tests.

use crate::backend::{Backend, BackendEvent, BackendWatch, TaggedBackendEvent, WatchRequest};
use crate::event_queue::EventQueue;
use crate::protocol::ProtocolError;

#[derive(Debug, Eq, PartialEq)]
pub enum Operation {
    Watch(WatchRequest, BackendWatch),
    Unwatch(BackendWatch),
    Shutdown,
}

/// Records watch operations and delivers injected events through the same
/// queue as the real backends.
pub struct FakeBackend {
    queue: EventQueue,
    operations: Vec<Operation>,
    next_handle: u64,
}

impl FakeBackend {
    /// Queue an event attributed to a physical watch.
    pub fn emit_for(&self, watch: BackendWatch, event: BackendEvent) {
        assert!(
            self.queue.sink().send(Some(watch), event),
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
        let queue = EventQueue::new();
        Self {
            queue,
            operations: Vec::new(),
            next_handle: 1,
        }
    }
}

#[expect(
    clippy::unused_async_trait_impl,
    reason = "Backend trait methods are async; this backend completes synchronously"
)]
impl Backend for FakeBackend {
    fn event_generation(&self) -> u64 {
        self.queue.generation()
    }

    async fn next_event(&mut self) -> Option<TaggedBackendEvent> {
        self.queue.next(|_| false).await
    }

    async fn watch(&mut self, request: WatchRequest) -> Result<BackendWatch, ProtocolError> {
        let handle = BackendWatch(self.next_handle);
        self.next_handle = self.next_handle.saturating_add(1);
        self.operations.push(Operation::Watch(request, handle));
        Ok(handle)
    }

    async fn unwatch(&mut self, watch: BackendWatch) -> Result<(), ProtocolError> {
        self.operations.push(Operation::Unwatch(watch));
        Ok(())
    }

    async fn shutdown(&mut self) -> Result<(), ProtocolError> {
        self.operations.push(Operation::Shutdown);
        Ok(())
    }
}
