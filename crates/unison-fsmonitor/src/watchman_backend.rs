use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Duration, sleep, timeout};
use watchman_client::fields::NameOnly;
use watchman_client::pdu::{SubscribeRequest, SyncTimeout};
use watchman_client::{CanonicalPath, Client, Connector, SubscriptionData};

use crate::backend::{
    Backend, BackendEvent, BackendLimits, BackendWatch, TaggedBackendEvent, WatchRequest,
};
use crate::protocol::ProtocolError;

/// Watchman subscription backend. Each physical watch owns a pump task which
/// translates Watchman unilateral messages to the common backend event stream.
pub struct WatchmanBackend {
    client: Client,
    connector: Connector,
    events: mpsc::Receiver<TaggedBackendEvent>,
    event_tx: mpsc::Sender<TaggedBackendEvent>,
    overflowed: Arc<AtomicBool>,
    /// Terminal failures that could not enter the bounded event channel,
    /// one slot per watch so a dead watch's failure can never erase a live
    /// watch's. The whole tagged event is preserved — including its watch
    /// and generation — so a watch removed before consumption is still
    /// identified as dead rather than surfacing as a global failure.
    failed: Arc<Mutex<HashMap<Option<BackendWatch>, TaggedBackendEvent>>>,
    generation: Arc<AtomicU64>,
    watches: HashMap<u64, WatchSlot>,
    next: u64,
    recovery_delays: [Duration; 3],
    recovery_attempts: usize,
    recovery_connect_timeout: Duration,
}

struct WatchSlot {
    request: WatchRequest,
    joined_after: u64,
    cancel: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl WatchmanBackend {
    pub async fn connect(connector: Connector) -> Result<Self, ProtocolError> {
        Self::connect_with_limits(connector, BackendLimits::default()).await
    }

    pub async fn connect_with_limits(
        connector: Connector,
        limits: BackendLimits,
    ) -> Result<Self, ProtocolError> {
        let client = connector
            .clone()
            .connect()
            .await
            .map_err(|_| ProtocolError::Backend)?;
        client.version().await.map_err(|_| ProtocolError::Backend)?;
        let (event_tx, events) = mpsc::channel(limits.callback_channel_capacity.max(1));
        Ok(Self {
            client,
            connector,
            events,
            event_tx,
            overflowed: Arc::new(AtomicBool::new(false)),
            failed: Arc::new(Mutex::new(HashMap::new())),
            generation: Arc::new(AtomicU64::new(1)),
            watches: HashMap::new(),
            next: 1,
            recovery_delays: limits.recovery_delays,
            recovery_attempts: limits.recovery_attempts.min(limits.recovery_delays.len()),
            recovery_connect_timeout: limits.recovery_connect_timeout,
        })
    }

    /// A backend-global signal: never tagged with a watch, so it is never
    /// rejected as a late event.
    fn global_event(&self, event: BackendEvent) -> TaggedBackendEvent {
        TaggedBackendEvent {
            watch: None,
            generation: self.generation.fetch_add(1, Ordering::AcqRel),
            event,
        }
    }

    pub async fn next_event(&mut self) -> Option<TaggedBackendEvent> {
        let event = loop {
            // Overflowed terminal failures take priority over queued and
            // rescan traffic, but still pass the dead-watch check: a watch
            // removed before the failure is consumed must not run the
            // recovery path, and must not hide another watch's live failure.
            if let Some(event) = take_overflowed_failure(&self.failed, &self.watches) {
                break event;
            }
            if self.overflowed.swap(false, Ordering::AcqRel) {
                tracing::warn!("Watchman event channel overflowed; scheduling full rescan");
                return Some(self.global_event(BackendEvent::RescanRequired(PathBuf::new())));
            }
            let event = self.events.recv().await?;
            if is_dead_watch_failure(&self.watches, &event) {
                // A queued terminal signal from a watch that has since been
                // removed is a late event: drop it rather than run recovery
                // and globalize the failure.
                tracing::debug!(watch = ?event.watch, "dropping failure from a removed watch");
                continue;
            }
            break event;
        };
        if !matches!(event.event, BackendEvent::Failed) {
            return Some(event);
        }
        tracing::warn!("Watchman subscription ended; attempting bounded recovery");
        let recovered = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(self.recover())
        });
        if recovered.is_ok() {
            // The connection gap is inherently uncertain. Conservatively
            // rescan every replica instead of relying on the first batch from
            // a replacement subscription.
            Some(self.global_event(BackendEvent::RescanRequired(PathBuf::new())))
        } else {
            tracing::error!("Watchman recovery exhausted; helper will terminate");
            Some(self.global_event(BackendEvent::Failed))
        }
    }

    async fn watch_async(&mut self, request: WatchRequest) -> Result<BackendWatch, ProtocolError> {
        let id = self.next;
        self.next = self.next.saturating_add(1);
        let joined_after = self.event_generation();
        let (cancel, task) = subscribe(
            self.client.clone(),
            self.event_tx.clone(),
            Arc::clone(&self.overflowed),
            Arc::clone(&self.failed),
            Arc::clone(&self.generation),
            BackendWatch(id),
            request.clone(),
        )
        .await?;
        self.watches.insert(
            id,
            WatchSlot {
                request,
                joined_after,
                cancel,
                task,
            },
        );
        Ok(BackendWatch(id))
    }

    async fn recover(&mut self) -> Result<(), ProtocolError> {
        let requests: Vec<_> = self
            .watches
            .iter()
            .map(|(&id, slot)| (id, slot.request.clone()))
            .collect();
        self.cancel_all().await;
        for delay in self
            .recovery_delays
            .into_iter()
            .take(self.recovery_attempts)
        {
            sleep(delay).await;
            tracing::debug!(
                backoff_ms = delay.as_millis(),
                "retrying Watchman connection"
            );
            let connect_timeout = self.recovery_connect_timeout;
            let client = match timeout(connect_timeout, self.connector.clone().connect()).await {
                Ok(Ok(client)) => client,
                Ok(Err(_)) | Err(_) => {
                    continue;
                }
            };
            let Ok(Ok(_)) = timeout(connect_timeout, client.version()).await else {
                continue;
            };
            let mut replacement = HashMap::new();
            let mut failed = false;
            for (id, request) in requests.iter().cloned() {
                let joined_after = self.event_generation();
                match subscribe(
                    client.clone(),
                    self.event_tx.clone(),
                    Arc::clone(&self.overflowed),
                    Arc::clone(&self.failed),
                    Arc::clone(&self.generation),
                    BackendWatch(id),
                    request.clone(),
                )
                .await
                {
                    Ok((cancel, task)) => {
                        replacement.insert(
                            id,
                            WatchSlot {
                                request,
                                joined_after,
                                cancel,
                                task,
                            },
                        );
                    }
                    Err(_) => {
                        failed = true;
                        break;
                    }
                }
            }
            if failed {
                cancel_slots(replacement).await;
                continue;
            }
            self.client = client;
            self.watches = replacement;
            tracing::warn!("Watchman recovery succeeded; scheduling conservative rescan");
            return Ok(());
        }
        Err(ProtocolError::Backend)
    }

    async fn cancel_all(&mut self) {
        let watches = std::mem::take(&mut self.watches);
        cancel_slots(watches).await;
    }

    async fn unwatch_async(&mut self, watch: BackendWatch) {
        if let Some(slot) = self.watches.remove(&watch.0) {
            cancel_slot(slot).await;
        }
    }
}

async fn subscribe(
    client: Client,
    event_tx: mpsc::Sender<TaggedBackendEvent>,
    overflowed: Arc<AtomicBool>,
    failed: Arc<Mutex<HashMap<Option<BackendWatch>, TaggedBackendEvent>>>,
    generation: Arc<AtomicU64>,
    watch: BackendWatch,
    request: WatchRequest,
) -> Result<(oneshot::Sender<()>, JoinHandle<()>), ProtocolError> {
    let canonical =
        CanonicalPath::canonicalize(&request.path).map_err(|_| ProtocolError::InvalidPath)?;
    let root = client
        .resolve_root(canonical)
        .await
        .map_err(|_| ProtocolError::Backend)?;
    let (subscription, _response) = client
        .subscribe::<NameOnly>(&root, SubscribeRequest::default())
        .await
        .map_err(|_| ProtocolError::Backend)?;
    tracing::debug!(watch_root = %root.path().display(), "started Watchman subscription");
    // A subscription response confirms registration, but not necessarily that
    // the underlying watcher has observed its first event. A synchronized
    // clock writes and observes a cookie, making `START`'s later `OK` a real
    // monitoring-activation boundary rather than a best-effort one.
    client
        .clock(&root, SyncTimeout::Default)
        .await
        .map_err(|_| ProtocolError::Backend)?;
    let root_path = root.path();
    let (cancel_tx, mut cancel_rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        let mut subscription = subscription;
        loop {
            tokio::select! {
                _ = &mut cancel_rx => {
                    let _ignored = timeout(Duration::from_secs(1), subscription.cancel()).await;
                    return;
                }
                result = subscription.next() => match result {
                    Ok(SubscriptionData::FilesChanged(batch)) => {
                        if batch.is_fresh_instance
                            && !queue_event(
                                &event_tx,
                                &overflowed,
                                &failed,
                                &generation,
                                Some(watch),
                                BackendEvent::RescanRequired(root_path.clone()),
                            )
                        {
                            return;
                        }
                        for file in batch.files.unwrap_or_default() {
                            let path = file.name.into_inner();
                            if !queue_event(
                                &event_tx,
                                &overflowed,
                                &failed,
                                &generation,
                                Some(watch),
                                BackendEvent::Changed(root_path.join(path)),
                            ) {
                                return;
                            }
                        }
                    }
                    Ok(SubscriptionData::StateEnter { state_name, .. }) => {
                        tracing::debug!(state = %state_name, "Watchman state enter");
                    }
                    Ok(SubscriptionData::StateLeave { state_name, .. }) => {
                        tracing::debug!(state = %state_name, "Watchman state leave");
                    }
                    Ok(SubscriptionData::Canceled) | Err(_) => {
                        let _ignored = queue_event(
                            &event_tx,
                            &overflowed,
                            &failed,
                            &generation,
                            Some(watch),
                            BackendEvent::Failed,
                        );
                        return;
                    }
                }
            }
        }
    });
    Ok((cancel_tx, task))
}

/// Deliver without back-pressuring a Watchman subscription pump. A burst that
/// exceeds the bounded queue is represented by a conservative whole-replica
/// rescan; a terminal loss remains terminal even if the queue was already
/// full.
fn queue_event(
    event_tx: &mpsc::Sender<TaggedBackendEvent>,
    overflowed: &AtomicBool,
    failed: &Mutex<HashMap<Option<BackendWatch>, TaggedBackendEvent>>,
    generation: &AtomicU64,
    watch: Option<BackendWatch>,
    event: BackendEvent,
) -> bool {
    let tagged = TaggedBackendEvent {
        watch,
        generation: generation.fetch_add(1, Ordering::AcqRel),
        event,
    };
    match event_tx.try_send(tagged) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Full(tagged))
            if matches!(tagged.event, BackendEvent::Failed) =>
        {
            // A terminal loss remains terminal even if the queue was already
            // full, and it keeps its ownership tag so a watch removed before
            // consumption is dropped as a late event, not a global exit.
            failed
                .lock()
                .expect("failed slot")
                .insert(tagged.watch, tagged);
            true
        }
        Err(mpsc::error::TrySendError::Full(_)) => {
            overflowed.store(true, Ordering::Release);
            true
        }
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    }
}

/// Whether an event is a terminal failure tagged with a watch the backend no
/// longer owns, or before its subscription was replaced during recovery.
/// It must be dropped rather than trigger recovery or surface globally.
fn is_dead_watch_failure(watches: &HashMap<u64, WatchSlot>, event: &TaggedBackendEvent) -> bool {
    matches!(event.event, BackendEvent::Failed)
        && event.watch.is_some_and(|watch| {
            watches
                .get(&watch.0)
                .is_none_or(|slot| event.generation < slot.joined_after)
        })
}

/// Collect every overflowed terminal failure, dropping ones whose watch was
/// removed and returning the first that still belongs to a live watch. One
/// live failure is enough: recovery rebuilds every subscription anyway. The
/// per-watch map keeps a dead watch's failure from erasing a live watch's.
fn take_overflowed_failure(
    failed: &Mutex<HashMap<Option<BackendWatch>, TaggedBackendEvent>>,
    watches: &HashMap<u64, WatchSlot>,
) -> Option<TaggedBackendEvent> {
    let mut failures = failed.lock().expect("failed slot");
    if failures.is_empty() {
        return None;
    }
    let mut live = None;
    for (_, tagged) in failures.drain() {
        if is_dead_watch_failure(watches, &tagged) {
            tracing::debug!(watch = ?tagged.watch, "dropping overflowed failure from a removed watch");
        } else if live.is_none() {
            live = Some(tagged);
        }
    }
    live
}

async fn cancel_slot(mut slot: WatchSlot) {
    let _ignored = slot.cancel.send(());
    if timeout(Duration::from_secs(2), &mut slot.task)
        .await
        .is_err()
    {
        slot.task.abort();
        let _ignored = slot.task.await;
    }
    tracing::debug!("canceled Watchman subscription");
}

async fn cancel_slots(slots: HashMap<u64, WatchSlot>) {
    for slot in slots.into_values() {
        cancel_slot(slot).await;
    }
}

impl Backend for WatchmanBackend {
    fn event_generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    async fn watch(&mut self, request: WatchRequest) -> Result<BackendWatch, ProtocolError> {
        self.watch_async(request).await
    }

    async fn unwatch(&mut self, watch: BackendWatch) -> Result<(), ProtocolError> {
        self.unwatch_async(watch).await;
        Ok(())
    }

    async fn shutdown(&mut self) -> Result<(), ProtocolError> {
        let watches: Vec<_> = self.watches.keys().copied().map(BackendWatch).collect();
        for watch in watches {
            self.unwatch(watch).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queued(watch: Option<BackendWatch>, event: BackendEvent) -> TaggedBackendEvent {
        TaggedBackendEvent {
            watch,
            generation: 1,
            event,
        }
    }

    #[test]
    fn full_watchman_event_channel_requests_a_conservative_rescan() {
        let (event_tx, _events) = mpsc::channel(1);
        event_tx
            .try_send(queued(
                None,
                BackendEvent::Changed(PathBuf::from("already-queued")),
            ))
            .expect("fill event channel");
        let overflowed = AtomicBool::new(false);
        let failed = Mutex::new(HashMap::new());
        let generation = AtomicU64::new(1);

        assert!(queue_event(
            &event_tx,
            &overflowed,
            &failed,
            &generation,
            Some(BackendWatch(1)),
            BackendEvent::Changed(PathBuf::from("dropped")),
        ));
        assert!(overflowed.load(Ordering::Acquire));
        assert!(failed.lock().expect("failed slot").is_empty());
    }

    #[test]
    fn terminal_loss_is_not_hidden_by_a_full_watchman_event_channel() {
        let (event_tx, _events) = mpsc::channel(1);
        event_tx
            .try_send(queued(
                None,
                BackendEvent::Changed(PathBuf::from("already-queued")),
            ))
            .expect("fill event channel");
        let overflowed = AtomicBool::new(false);
        let failed = Mutex::new(HashMap::new());
        let generation = AtomicU64::new(1);

        assert!(queue_event(
            &event_tx,
            &overflowed,
            &failed,
            &generation,
            Some(BackendWatch(1)),
            BackendEvent::Failed,
        ));
        assert!(!overflowed.load(Ordering::Acquire));
        let stored = failed
            .lock()
            .expect("failed slot")
            .remove(&Some(BackendWatch(1)))
            .expect("overflowed failure was preserved");
        assert_eq!(stored.watch, Some(BackendWatch(1)));
        assert_eq!(stored.event, BackendEvent::Failed);
    }

    /// A terminal failure that missed a full channel keeps its watch tag, so
    /// a watch reset out from under the queued failure is recognized as dead
    /// — the event drops instead of surfacing as an untagged global failure.
    #[tokio::test]
    async fn an_overflowed_failure_from_a_removed_watch_is_dead_not_global() {
        let (event_tx, _events) = mpsc::channel(1);
        event_tx
            .try_send(queued(
                None,
                BackendEvent::Changed(PathBuf::from("already-queued")),
            ))
            .expect("fill event channel");
        let overflowed = AtomicBool::new(false);
        let failed = Mutex::new(HashMap::new());
        let generation = AtomicU64::new(1);

        assert!(queue_event(
            &event_tx,
            &overflowed,
            &failed,
            &generation,
            Some(BackendWatch(7)),
            BackendEvent::Failed,
        ));
        let stored = failed
            .lock()
            .expect("failed slot")
            .remove(&Some(BackendWatch(7)))
            .expect("overflowed failure was preserved");
        // The watch was reset before the failure was consumed: the preserved
        // tag makes the stored event a dead-watch failure.
        assert!(is_dead_watch_failure(&HashMap::new(), &stored));
        // A watch that still owns its slot would take the recovery path.
        let mut watches = HashMap::new();
        let (cancel, _) = oneshot::channel();
        watches.insert(
            7,
            WatchSlot {
                request: WatchRequest {
                    logical_id: 1,
                    generation: 1,
                    path: PathBuf::from("/watched"),
                },
                joined_after: 1,
                cancel,
                task: tokio::spawn(async {}),
            },
        );
        assert!(!is_dead_watch_failure(&watches, &stored));
    }

    /// Two watches fail while the channel is full; the later watch is
    /// removed before consumption. Its dead failure must not erase the
    /// earlier live watch's: `take_overflowed_failure` discards the dead
    /// slot and still returns the live failure for recovery.
    #[tokio::test]
    async fn a_dead_watchs_overflowed_failure_cannot_mask_a_live_watchs() {
        let (event_tx, _events) = mpsc::channel(1);
        event_tx
            .try_send(queued(
                None,
                BackendEvent::Changed(PathBuf::from("already-queued")),
            ))
            .expect("fill event channel");
        let overflowed = AtomicBool::new(false);
        let failed = Mutex::new(HashMap::new());
        let generation = AtomicU64::new(1);

        assert!(queue_event(
            &event_tx,
            &overflowed,
            &failed,
            &generation,
            Some(BackendWatch(7)),
            BackendEvent::Failed,
        ));
        assert!(queue_event(
            &event_tx,
            &overflowed,
            &failed,
            &generation,
            Some(BackendWatch(8)),
            BackendEvent::Failed,
        ));
        // Watch 8 is removed while watch 7 stays registered: only 7's
        // failure may drive recovery.
        let mut watches = HashMap::new();
        let (cancel, _) = oneshot::channel();
        watches.insert(
            7,
            WatchSlot {
                request: WatchRequest {
                    logical_id: 1,
                    generation: 1,
                    path: PathBuf::from("/watched"),
                },
                joined_after: 1,
                cancel,
                task: tokio::spawn(async {}),
            },
        );
        let live = take_overflowed_failure(&failed, &watches)
            .expect("live watch failure survives the dead one");
        assert_eq!(live.watch, Some(BackendWatch(7)));
        assert!(failed.lock().expect("failed slot").is_empty());
    }

    #[tokio::test]
    async fn replacement_subscription_rejects_old_failures_but_accepts_new_ones() {
        let mut watches = HashMap::new();
        let (cancel, _) = oneshot::channel();
        watches.insert(
            7,
            WatchSlot {
                request: WatchRequest {
                    logical_id: 1,
                    generation: 1,
                    path: PathBuf::from("/watched"),
                },
                joined_after: 2,
                cancel,
                task: tokio::spawn(async {}),
            },
        );
        let old = queued(Some(BackendWatch(7)), BackendEvent::Failed);
        assert!(is_dead_watch_failure(&watches, &old));
        let failed = Mutex::new(HashMap::from([(old.watch, old)]));
        assert!(take_overflowed_failure(&failed, &watches).is_none());
        let live = TaggedBackendEvent {
            watch: Some(BackendWatch(7)),
            generation: 2,
            event: BackendEvent::Failed,
        };
        assert!(!is_dead_watch_failure(&watches, &live));
        failed
            .lock()
            .expect("failed slot")
            .insert(live.watch, live.clone());
        assert_eq!(take_overflowed_failure(&failed, &watches), Some(live));
    }

    #[tokio::test]
    async fn a_removed_watchs_queued_failure_is_dead_not_global() {
        // A live watch keeps its slot; a queued failure tagged with a watch
        // whose slot is already gone (removed after the failure was produced)
        // must be dropped rather than converted into a global recovery cycle.
        let mut watches = HashMap::new();
        let (cancel, _) = oneshot::channel();
        watches.insert(
            2,
            WatchSlot {
                request: WatchRequest {
                    logical_id: 1,
                    generation: 1,
                    path: PathBuf::from("/watched"),
                },
                joined_after: 1,
                cancel,
                task: tokio::spawn(async {}),
            },
        );

        assert!(is_dead_watch_failure(
            &watches,
            &queued(Some(BackendWatch(1)), BackendEvent::Failed),
        ));
        // A live watch's failure still takes the recovery path.
        assert!(!is_dead_watch_failure(
            &watches,
            &queued(Some(BackendWatch(2)), BackendEvent::Failed),
        ));
        // Non-failure events and backend-global failures are never dropped.
        assert!(!is_dead_watch_failure(
            &watches,
            &queued(Some(BackendWatch(1)), BackendEvent::Changed("path".into())),
        ));
        assert!(!is_dead_watch_failure(
            &watches,
            &queued(None, BackendEvent::Failed),
        ));
    }
}
