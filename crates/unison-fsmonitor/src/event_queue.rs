use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::sync::mpsc;

use crate::backend::{BackendEvent, BackendWatch, TaggedBackendEvent};

/// Events buffered per backend before a burst collapses into one rescan.
const EVENT_CHANNEL_CAPACITY: usize = 256;

type FailedSlots = Mutex<HashMap<Option<BackendWatch>, TaggedBackendEvent>>;

/// Producer half of a backend's bounded event channel, cloned into watcher
/// callbacks and subscription tasks. Delivery never back-pressures the caller.
#[derive(Clone)]
pub(crate) struct EventSink {
    tx: mpsc::Sender<TaggedBackendEvent>,
    overflowed: Arc<AtomicBool>,
    failed: Arc<FailedSlots>,
    generation: Arc<AtomicU64>,
}

impl EventSink {
    /// Returns `false` once the consumer is gone.
    ///
    /// A burst that exceeds the channel sets the overflow flag, which the
    /// consumer reports as one conservative whole-replica rescan. A terminal
    /// `Failed` is never folded into that flag: it goes to a per-watch slot,
    /// keeping its watch tag so a watch removed before consumption is dropped
    /// as a late event instead of surfacing as a global exit.
    pub(crate) fn send(&self, watch: Option<BackendWatch>, event: BackendEvent) -> bool {
        let tagged = self.tag(watch, event);
        match self.tx.try_send(tagged) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(tagged))
                if matches!(tagged.event, BackendEvent::Failed) =>
            {
                lock(&self.failed).insert(tagged.watch, tagged);
                true
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.overflowed.store(true, Ordering::Release);
                true
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }

    fn tag(&self, watch: Option<BackendWatch>, event: BackendEvent) -> TaggedBackendEvent {
        TaggedBackendEvent {
            watch,
            generation: self.generation.fetch_add(1, Ordering::AcqRel),
            event,
        }
    }
}

/// Consumer half of a backend's event channel. It owns the convention that
/// makes overflow and terminal failure survive a full channel, so backends
/// share one `next` instead of each re-implementing the drain order.
pub(crate) struct EventQueue {
    sink: EventSink,
    events: mpsc::Receiver<TaggedBackendEvent>,
}

impl EventQueue {
    pub(crate) fn new() -> Self {
        Self::with_capacity(EVENT_CHANNEL_CAPACITY)
    }

    fn with_capacity(capacity: usize) -> Self {
        let (tx, events) = mpsc::channel(capacity);
        Self {
            sink: EventSink {
                tx,
                overflowed: Arc::new(AtomicBool::new(false)),
                failed: Arc::new(Mutex::new(HashMap::new())),
                generation: Arc::new(AtomicU64::new(1)),
            },
            events,
        }
    }

    pub(crate) fn sink(&self) -> EventSink {
        self.sink.clone()
    }

    /// The generation the next produced event will carry. Every delivered
    /// event is tagged below this value.
    pub(crate) fn generation(&self) -> u64 {
        self.sink.generation.load(Ordering::Acquire)
    }

    /// A backend-global signal: untagged, so it is never rejected as a late
    /// event.
    pub(crate) fn global(&self, event: BackendEvent) -> TaggedBackendEvent {
        self.sink.tag(None, event)
    }

    /// Wait for the next event. Failures that missed the full channel take
    /// priority, then a pending overflow becomes a global rescan, then queued
    /// events arrive in order. `is_dead_failure` identifies a terminal
    /// failure from a watch the backend no longer owns; such failures are
    /// dropped, and must not hide another watch's live failure.
    pub(crate) async fn next(
        &mut self,
        is_dead_failure: impl Fn(&TaggedBackendEvent) -> bool,
    ) -> Option<TaggedBackendEvent> {
        loop {
            if let Some(failure) = self.take_stashed_failure(&is_dead_failure) {
                return Some(failure);
            }
            if let Some(rescan) = self.take_overflow() {
                return Some(rescan);
            }
            let event = self.events.recv().await?;
            if matches!(event.event, BackendEvent::Failed) {
                if is_dead_failure(&event) {
                    tracing::debug!(watch = ?event.watch, "dropping failure from a removed watch");
                    continue;
                }
                return Some(event);
            }
            // The wake-up event cannot make the loss precise, so an overflow
            // recorded while waiting supersedes it.
            return Some(self.take_overflow().unwrap_or(event));
        }
    }

    fn take_stashed_failure(
        &self,
        is_dead_failure: &impl Fn(&TaggedBackendEvent) -> bool,
    ) -> Option<TaggedBackendEvent> {
        let mut failed = lock(&self.sink.failed);
        while let Some(watch) = failed.keys().next().copied() {
            let Some(tagged) = failed.remove(&watch) else {
                break;
            };
            if is_dead_failure(&tagged) {
                tracing::debug!(watch = ?tagged.watch, "dropping overflowed failure from a removed watch");
            } else {
                return Some(tagged);
            }
        }
        None
    }

    fn take_overflow(&self) -> Option<TaggedBackendEvent> {
        if !self.sink.overflowed.swap(false, Ordering::AcqRel) {
            return None;
        }
        tracing::warn!("backend event channel overflowed; scheduling full rescan");
        Some(self.global(BackendEvent::RescanRequired(PathBuf::new())))
    }
}

#[track_caller]
#[expect(
    clippy::expect_used,
    reason = "a poisoned slot means a sender panicked"
)]
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().expect("failed slot lock poisoned")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn changed(name: &str) -> BackendEvent {
        BackendEvent::Changed(name.into())
    }

    #[tokio::test]
    async fn overflow_replaces_the_queued_events_with_one_global_rescan() {
        let mut queue = EventQueue::with_capacity(1);
        let sink = queue.sink();
        assert!(sink.send(Some(BackendWatch(1)), changed("queued")));
        assert!(sink.send(Some(BackendWatch(1)), changed("dropped")));

        let rescan = queue.next(|_| false).await.expect("rescan");
        assert_eq!(rescan.watch, None);
        assert_eq!(rescan.event, BackendEvent::RescanRequired(PathBuf::new()));
        assert_eq!(
            queue.next(|_| false).await.map(|tagged| tagged.event),
            Some(changed("queued"))
        );
    }

    #[tokio::test]
    async fn terminal_failures_keep_their_watch_tag_when_the_channel_is_full() {
        let mut queue = EventQueue::with_capacity(1);
        let sink = queue.sink();
        assert!(sink.send(None, changed("queued")));
        assert!(sink.send(Some(BackendWatch(1)), BackendEvent::Failed));
        assert!(sink.send(Some(BackendWatch(2)), BackendEvent::Failed));

        let first = queue.next(|_| false).await.expect("first failure");
        let second = queue.next(|_| false).await.expect("second failure");
        let mut watches = [first.watch, second.watch];
        watches.sort_by_key(|watch| watch.map(|watch| watch.0));
        assert_eq!(watches, [Some(BackendWatch(1)), Some(BackendWatch(2))]);
        assert_eq!(first.event, BackendEvent::Failed);
        assert_eq!(second.event, BackendEvent::Failed);
        // The full channel's failure was not mistaken for an overflow.
        assert_eq!(
            queue.next(|_| false).await.map(|tagged| tagged.event),
            Some(changed("queued"))
        );
    }

    #[tokio::test]
    async fn a_dead_watchs_failure_cannot_mask_a_live_watchs() {
        let mut queue = EventQueue::with_capacity(1);
        let sink = queue.sink();
        assert!(sink.send(None, changed("queued")));
        assert!(sink.send(Some(BackendWatch(7)), BackendEvent::Failed));
        assert!(sink.send(Some(BackendWatch(8)), BackendEvent::Failed));

        let live = queue
            .next(|tagged| tagged.watch == Some(BackendWatch(8)))
            .await
            .expect("live failure");
        assert_eq!(live.watch, Some(BackendWatch(7)));
        assert_eq!(
            queue
                .next(|tagged| tagged.watch == Some(BackendWatch(8)))
                .await
                .map(|tagged| tagged.event),
            Some(changed("queued"))
        );
    }

    #[tokio::test]
    async fn a_queued_dead_failure_is_skipped() {
        let mut queue = EventQueue::with_capacity(4);
        let sink = queue.sink();
        assert!(sink.send(Some(BackendWatch(1)), BackendEvent::Failed));
        assert!(sink.send(Some(BackendWatch(2)), changed("live")));

        let next = queue
            .next(|tagged| tagged.watch == Some(BackendWatch(1)))
            .await
            .expect("event after the dead failure");
        assert_eq!(next.event, changed("live"));
    }

    #[tokio::test]
    async fn a_failure_woken_by_overflow_stays_a_failure() {
        let mut queue = EventQueue::with_capacity(1);
        let sink = queue.sink();
        tokio::spawn(async move {
            // Run after `next` has started waiting on the empty channel.
            tokio::task::yield_now().await;
            assert!(sink.send(Some(BackendWatch(1)), BackendEvent::Failed));
            sink.overflowed.store(true, Ordering::Release);
        });

        let failure = queue.next(|_| false).await.expect("terminal failure");
        assert_eq!(failure.event, BackendEvent::Failed);
        assert_eq!(failure.watch, Some(BackendWatch(1)));
    }

    #[test]
    fn sending_reports_when_the_consumer_is_gone() {
        let queue = EventQueue::with_capacity(1);
        let sink = queue.sink();
        drop(queue);
        assert!(!sink.send(None, changed("orphan")));
    }

    #[test]
    fn global_events_take_the_next_generation() {
        let queue = EventQueue::with_capacity(1);
        let first = queue.generation();
        let global = queue.global(BackendEvent::RescanRequired(PathBuf::new()));
        assert_eq!(global.generation, first);
        assert!(queue.generation() > global.generation);
    }
}
