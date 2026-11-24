use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::sync::mpsc;

use crate::backend::{BackendEvent, BackendWatch, Sequence, TaggedBackendEvent};

/// Events buffered per backend before a burst collapses into one rescan.
const EVENT_CHANNEL_CAPACITY: usize = 256;

/// The generation of a queue's first event; nothing is produced below it.
pub(crate) const FIRST_GENERATION: u64 = 1;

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

    /// The generation the next produced event will carry.
    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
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
/// makes overflow and terminal failure survive a full channel.
struct EventQueue {
    sink: EventSink,
    events: mpsc::Receiver<TaggedBackendEvent>,
}

impl EventQueue {
    fn with_capacity(capacity: usize) -> Self {
        let (tx, events) = mpsc::channel(capacity);
        Self {
            sink: EventSink {
                tx,
                overflowed: Arc::new(AtomicBool::new(false)),
                failed: Arc::new(Mutex::new(HashMap::new())),
                generation: Arc::new(AtomicU64::new(FIRST_GENERATION)),
            },
            events,
        }
    }

    /// Wait for the next event. Failures that missed the full channel take
    /// priority, then a pending overflow becomes a global rescan, then queued
    /// events arrive in order.
    async fn next(&mut self) -> Option<TaggedBackendEvent> {
        if let Some(failure) = self.take_stashed_failure() {
            return Some(failure);
        }
        if let Some(rescan) = self.take_overflow() {
            return Some(rescan);
        }
        let event = self.events.recv().await?;
        if matches!(event.event, BackendEvent::Failed) {
            return Some(event);
        }
        // The wake-up event cannot make the loss precise, so an overflow
        // recorded while waiting supersedes it.
        Some(self.take_overflow().unwrap_or(event))
    }

    fn take_stashed_failure(&self) -> Option<TaggedBackendEvent> {
        let mut failed = lock(&self.sink.failed);
        let watch = failed.keys().next().copied()?;
        failed.remove(&watch)
    }

    fn take_overflow(&self) -> Option<TaggedBackendEvent> {
        if !self.sink.overflowed.swap(false, Ordering::AcqRel) {
            return None;
        }
        tracing::warn!("backend event channel overflowed; scheduling full rescan");
        Some(
            self.sink
                .tag(None, BackendEvent::RescanRequired(PathBuf::new())),
        )
    }
}

/// The event queue, handle numbering and per-watch state that every backend
/// shares, plus the one rule for which delivered events are still live.
pub(crate) struct WatchSet<S> {
    queue: EventQueue,
    handles: Sequence,
    watches: HashMap<BackendWatch, S>,
    /// Watch-tagged events produced before this generation belong to a
    /// connection that recovery replaced.
    live_from: u64,
}

impl<S> WatchSet<S> {
    pub(crate) fn new() -> Self {
        Self::with_queue(EventQueue::with_capacity(EVENT_CHANNEL_CAPACITY))
    }

    fn with_queue(queue: EventQueue) -> Self {
        Self {
            queue,
            handles: Sequence::new(),
            watches: HashMap::new(),
            live_from: FIRST_GENERATION,
        }
    }

    pub(crate) fn sink(&self) -> EventSink {
        self.queue.sink.clone()
    }

    pub(crate) fn generation(&self) -> u64 {
        self.queue.sink.generation()
    }

    pub(crate) fn allocate(&mut self) -> BackendWatch {
        BackendWatch(self.handles.allocate())
    }

    pub(crate) fn insert(&mut self, watch: BackendWatch, state: S) {
        self.watches.insert(watch, state);
    }

    pub(crate) fn remove(&mut self, watch: BackendWatch) -> Option<S> {
        self.watches.remove(&watch)
    }

    /// Remove every watch. Their queued events are dropped as late.
    pub(crate) fn take_all(&mut self) -> HashMap<BackendWatch, S> {
        std::mem::take(&mut self.watches)
    }

    /// Install the watches that replaced the old ones. `live_from` is the
    /// generation read after the old producers stopped and before the new ones
    /// started, so leftovers of the old connection are dropped as late.
    pub(crate) fn replace_all(&mut self, watches: HashMap<BackendWatch, S>, live_from: u64) {
        self.watches = watches;
        self.live_from = live_from;
    }

    /// The next event of a watch that is still open, or a backend-global one.
    /// Late events from removed watches are dropped whatever their kind, so a
    /// dead watch's failure cannot hide a live watch's.
    pub(crate) async fn next(&mut self) -> Option<TaggedBackendEvent> {
        loop {
            let event = self.queue.next().await?;
            let live = event.watch.is_none_or(|watch| {
                self.watches.contains_key(&watch) && event.generation >= self.live_from
            });
            if live {
                return Some(event);
            }
            tracing::debug!(watch = ?event.watch, "dropping late event from a removed watch");
        }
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

    fn set_with_capacity(capacity: usize, open: &[u64]) -> WatchSet<()> {
        let mut set = WatchSet::with_queue(EventQueue::with_capacity(capacity));
        for &watch in open {
            set.insert(BackendWatch(watch), ());
        }
        set
    }

    #[tokio::test]
    async fn overflow_replaces_the_queued_events_with_one_global_rescan() {
        let mut set = set_with_capacity(1, &[1]);
        let sink = set.sink();
        assert!(sink.send(Some(BackendWatch(1)), changed("queued")));
        assert!(sink.send(Some(BackendWatch(1)), changed("dropped")));

        let rescan = set.next().await.expect("rescan");
        assert_eq!(rescan.watch, None);
        assert_eq!(rescan.event, BackendEvent::RescanRequired(PathBuf::new()));
        assert_eq!(
            set.next().await.map(|tagged| tagged.event),
            Some(changed("queued"))
        );
    }

    #[tokio::test]
    async fn failures_missing_the_full_channel_keep_their_watch_and_never_become_a_rescan() {
        let mut set = set_with_capacity(1, &[7, 8]);
        let sink = set.sink();
        assert!(sink.send(None, changed("queued")));
        assert!(sink.send(Some(BackendWatch(7)), BackendEvent::Failed));
        assert!(sink.send(Some(BackendWatch(8)), BackendEvent::Failed));

        let mut failed = Vec::new();
        for _ in 0..2 {
            let failure = set.next().await.expect("stashed failure");
            assert_eq!(failure.event, BackendEvent::Failed);
            failed.push(failure.watch);
        }
        failed.sort_by_key(|watch| watch.map(|watch| watch.0));
        assert_eq!(failed, [Some(BackendWatch(7)), Some(BackendWatch(8))]);
        assert_eq!(
            set.next().await.map(|tagged| tagged.event),
            Some(changed("queued"))
        );
    }

    #[tokio::test]
    async fn a_removed_watchs_events_cannot_mask_a_live_watchs() {
        let mut set = set_with_capacity(1, &[8]);
        let sink = set.sink();
        assert!(sink.send(None, changed("queued")));
        assert!(sink.send(Some(BackendWatch(7)), BackendEvent::Failed));
        assert!(sink.send(Some(BackendWatch(8)), BackendEvent::Failed));

        let live = set.next().await.expect("live failure");
        assert_eq!(live.watch, Some(BackendWatch(8)));
        assert_eq!(
            set.next().await.map(|tagged| tagged.event),
            Some(changed("queued"))
        );
    }

    #[tokio::test]
    async fn events_from_before_a_replacement_are_dropped() {
        let mut set = set_with_capacity(8, &[1]);
        let sink = set.sink();
        assert!(sink.send(Some(BackendWatch(1)), BackendEvent::Failed));
        let live_from = set.generation();
        let old = set.take_all();
        set.replace_all(old, live_from);
        assert!(sink.send(Some(BackendWatch(1)), changed("fresh")));

        assert_eq!(
            set.next().await.map(|tagged| tagged.event),
            Some(changed("fresh"))
        );
    }

    #[tokio::test]
    async fn a_failure_arriving_with_an_overflow_stays_a_failure() {
        let mut set = set_with_capacity(1, &[1]);
        let sink = set.sink();
        tokio::spawn(async move {
            // Runs after `next` is waiting on the empty channel.
            tokio::task::yield_now().await;
            assert!(sink.send(Some(BackendWatch(1)), BackendEvent::Failed));
            assert!(sink.send(Some(BackendWatch(1)), changed("overflowing")));
        });

        let failure = set.next().await.expect("terminal failure");
        assert_eq!(failure.event, BackendEvent::Failed);
        assert_eq!(failure.watch, Some(BackendWatch(1)));
        let rescan = set.next().await.expect("overflow rescan");
        assert_eq!(rescan.event, BackendEvent::RescanRequired(PathBuf::new()));
    }

    #[test]
    fn sending_reports_when_the_consumer_is_gone() {
        let set = set_with_capacity(1, &[]);
        let sink = set.sink();
        drop(set);
        assert!(!sink.send(None, changed("orphan")));
    }
}
