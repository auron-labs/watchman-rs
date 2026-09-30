//! Deterministic backend for consumers' tests and backend-independent tests.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::sync::mpsc::{self, Receiver, Sender};

use crate::backend::{Backend, BackendEvent, BackendWatch, TaggedBackendEvent, WatchRequest};
use crate::protocol::ProtocolError;

#[derive(Debug, Eq, PartialEq)]
pub enum Operation {
    Watch(WatchRequest, BackendWatch),
    Unwatch(BackendWatch),
    Shutdown,
}

/// A controllable mock backend with bounded event delivery and an operation log.
pub struct FakeBackend {
    event_tx: Sender<TaggedBackendEvent>,
    events: Receiver<TaggedBackendEvent>,
    overflowed: Arc<AtomicBool>,
    operations: Vec<Operation>,
    next_handle: u64,
    generation: AtomicU64,
}

impl FakeBackend {
    pub fn new(callback_capacity: usize) -> Self {
        let (event_tx, events) = mpsc::channel(callback_capacity.max(1));
        let overflowed = Arc::new(AtomicBool::new(false));
        Self {
            event_tx,
            events,
            overflowed,
            operations: Vec::new(),
            next_handle: 1,
            generation: AtomicU64::new(1),
        }
    }

    /// Queue a backend-global event (no watch tag), like the real backends'
    /// overflow and terminal-failure signals.
    pub fn emit(&self, event: BackendEvent) -> Result<(), BackendEvent> {
        self.push(None, event)
    }

    /// Queue an event attributed to a watch, like real backends tagging each
    /// delivery with the physical watch that produced it.
    pub fn emit_for(&self, watch: BackendWatch, event: BackendEvent) -> Result<(), BackendEvent> {
        self.push(Some(watch), event)
    }

    fn push(&self, watch: Option<BackendWatch>, event: BackendEvent) -> Result<(), BackendEvent> {
        let generation = self.generation_next();
        self.event_tx
            .try_send(TaggedBackendEvent {
                watch,
                generation,
                event,
            })
            .map_err(|error| {
                self.overflowed.store(true, Ordering::Release);
                error.into_inner().event
            })
    }

    fn generation_next(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::AcqRel)
    }

    pub async fn next_event(&mut self) -> Option<TaggedBackendEvent> {
        if self.overflowed.swap(false, Ordering::AcqRel) {
            return Some(TaggedBackendEvent {
                watch: None,
                generation: self.generation_next(),
                event: BackendEvent::RescanRequired(std::path::PathBuf::new()),
            });
        }
        let event = self.events.recv().await?;
        if self.overflowed.swap(false, Ordering::AcqRel) {
            Some(TaggedBackendEvent {
                watch: None,
                generation: self.generation_next(),
                event: BackendEvent::RescanRequired(std::path::PathBuf::new()),
            })
        } else {
            Some(event)
        }
    }

    pub fn operations(&self) -> &[Operation] {
        &self.operations
    }
}

impl Default for FakeBackend {
    fn default() -> Self {
        Self::new(256)
    }
}

impl Backend for FakeBackend {
    fn event_generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn callback_overflow_requests_a_conservative_rescan() {
        let mut backend = FakeBackend::new(1);
        backend
            .emit(BackendEvent::Changed("queued".into()))
            .expect("fill callback channel");
        assert!(
            backend
                .emit(BackendEvent::Changed("dropped".into()))
                .is_err()
        );
        assert_eq!(
            backend.next_event().await.map(|tagged| tagged.event),
            Some(BackendEvent::RescanRequired("".into()))
        );
    }
}
