use std::collections::HashMap;
use std::path::Path;

use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};

use crate::backend::{
    Backend, BackendEvent, BackendWatch, TaggedBackendEvent, WatchRequest, backend_error,
    nearest_existing_dir,
};
use crate::event_queue::EventQueue;
use crate::protocol::ProtocolError;

/// Recursive native-notification backend. The watcher callback never touches
/// protocol state: it only sends normalized events to the process task.
pub struct NotifyBackend {
    queue: EventQueue,
    watches: HashMap<u64, RecommendedWatcher>,
    next: u64,
}

impl Default for NotifyBackend {
    fn default() -> Self {
        Self {
            queue: EventQueue::new(),
            watches: HashMap::new(),
            next: 1,
        }
    }
}

#[expect(
    clippy::unused_async_trait_impl,
    reason = "Backend trait methods are async; this backend completes synchronously"
)]
impl Backend for NotifyBackend {
    fn event_generation(&self) -> u64 {
        self.queue.generation()
    }

    async fn next_event(&mut self) -> Option<TaggedBackendEvent> {
        // Every notify failure is terminal, so there is no dead-watch filter
        // here; the monitor drops failures from watches it already removed.
        self.queue.next(|_| false).await
    }

    async fn watch(&mut self, request: WatchRequest) -> Result<BackendWatch, ProtocolError> {
        let path = nearest_existing_dir(&request.path)
            .ok_or(ProtocolError::InvalidPath)?
            .to_path_buf();
        let id = self.next;
        self.next = self.next.saturating_add(1);
        let tag = BackendWatch(id);
        let sink = self.queue.sink();
        let rescan_root = path.clone();
        let mut watcher = notify::recommended_watcher(move |result: notify::Result<Event>| {
            for event in normalize(result, &rescan_root) {
                if !sink.send(Some(tag), event) {
                    return;
                }
            }
        })
        .map_err(backend_error("create native watcher"))?;
        watcher
            .watch(&path, RecursiveMode::Recursive)
            .map_err(backend_error("add native recursive watch"))?;
        self.watches.insert(id, watcher);
        tracing::debug!(watch = %path.display(), "added native recursive watch");

        Ok(tag)
    }

    async fn unwatch(&mut self, watch: BackendWatch) -> Result<(), ProtocolError> {
        self.watches.remove(&watch.0);
        tracing::debug!(watch = watch.0, "removed native recursive watch");
        Ok(())
    }

    async fn shutdown(&mut self) -> Result<(), ProtocolError> {
        self.watches.clear();
        Ok(())
    }
}

/// Explicit overflow remains recoverable. A callback error cannot guarantee
/// continued coverage, so it is fatal rather than an attempted rescan.
/// Rescans carry the watched path so the monitor scopes them to the owning
/// replica instead of rescanning every replica on one watch's signal.
fn normalize(result: notify::Result<Event>, rescan_root: &Path) -> Vec<BackendEvent> {
    match result {
        Ok(event) if event.need_rescan() || event.paths.is_empty() => {
            vec![BackendEvent::RescanRequired(rescan_root.to_path_buf())]
        }
        Ok(event) => event.paths.into_iter().map(BackendEvent::Changed).collect(),
        Err(error) => {
            tracing::warn!(%error, "native watcher reported a failure");
            vec![BackendEvent::Failed]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_watcher_failure_is_not_a_recoverable_rescan() {
        let rescan_root = Path::new("/watched");
        assert_eq!(
            normalize(Err(notify::Error::generic("runtime error")), rescan_root),
            vec![BackendEvent::Failed]
        );
        assert_eq!(
            normalize(Ok(Event::default()), rescan_root),
            vec![BackendEvent::RescanRequired(rescan_root.to_path_buf())]
        );
    }
}
