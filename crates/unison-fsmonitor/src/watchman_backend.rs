use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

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
    failed: Arc<AtomicBool>,
    watches: HashMap<u64, WatchSlot>,
    next: u64,
}

struct WatchSlot {
    request: WatchRequest,
    cancel: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl WatchmanBackend {
    pub async fn connect(connector: Connector) -> Result<Self, ProtocolError> {
        Self::connect_with_capacity(
            connector,
            BackendLimits::default().callback_channel_capacity,
        )
        .await
    }

    pub async fn connect_with_capacity(
        connector: Connector,
        capacity: usize,
    ) -> Result<Self, ProtocolError> {
        let client = connector
            .clone()
            .connect()
            .await
            .map_err(|_| ProtocolError::Backend)?;
        client.version().await.map_err(|_| ProtocolError::Backend)?;
        let (event_tx, events) = mpsc::channel(capacity.max(1));
        Ok(Self {
            client,
            connector,
            events,
            event_tx,
            overflowed: Arc::new(AtomicBool::new(false)),
            failed: Arc::new(AtomicBool::new(false)),
            watches: HashMap::new(),
            next: 1,
        })
    }

    pub async fn next_event(&mut self) -> Option<TaggedBackendEvent> {
        if self.failed.swap(false, Ordering::AcqRel) {
            return Some((None, BackendEvent::Failed));
        }
        if self.overflowed.swap(false, Ordering::AcqRel) {
            tracing::warn!("Watchman event channel overflowed; scheduling full rescan");
            return Some((None, BackendEvent::RescanRequired(PathBuf::new())));
        }
        let event = self.events.recv().await?;
        if !matches!(event.1, BackendEvent::Failed) {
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
            Some((None, BackendEvent::RescanRequired(PathBuf::new())))
        } else {
            tracing::error!("Watchman recovery exhausted; helper will terminate");
            Some((None, BackendEvent::Failed))
        }
    }

    async fn watch_async(&mut self, request: WatchRequest) -> Result<BackendWatch, ProtocolError> {
        let id = self.next;
        self.next = self.next.saturating_add(1);
        let (cancel, task) = subscribe(
            self.client.clone(),
            self.event_tx.clone(),
            Arc::clone(&self.overflowed),
            Arc::clone(&self.failed),
            BackendWatch(id),
            request.clone(),
        )
        .await?;
        self.watches.insert(
            id,
            WatchSlot {
                request,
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
        for delay in [
            Duration::from_millis(100),
            Duration::from_millis(500),
            Duration::from_secs(2),
        ]
        .into_iter()
        {
            sleep(delay).await;
            tracing::debug!(
                backoff_ms = delay.as_millis(),
                "retrying Watchman connection"
            );
            let client =
                match timeout(Duration::from_secs(2), self.connector.clone().connect()).await {
                    Ok(Ok(client)) => client,
                    Ok(Err(_)) | Err(_) => {
                        continue;
                    }
                };
            let Ok(Ok(_)) = timeout(Duration::from_secs(2), client.version()).await else {
                continue;
            };
            let mut replacement = HashMap::new();
            let mut failed = false;
            for (id, request) in requests.iter().cloned() {
                match subscribe(
                    client.clone(),
                    self.event_tx.clone(),
                    Arc::clone(&self.overflowed),
                    Arc::clone(&self.failed),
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
            self.next = self
                .watches
                .keys()
                .max()
                .copied()
                .unwrap_or_default()
                .saturating_add(1);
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
    failed: Arc<AtomicBool>,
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
                                (Some(watch), BackendEvent::RescanRequired(root_path.clone())),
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
                                (Some(watch), BackendEvent::Changed(root_path.join(path))),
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
                            (Some(watch), BackendEvent::Failed),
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
    failed: &AtomicBool,
    event: TaggedBackendEvent,
) -> bool {
    match event_tx.try_send(event) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Full((_, BackendEvent::Failed))) => {
            failed.store(true, Ordering::Release);
            true
        }
        Err(mpsc::error::TrySendError::Full(_)) => {
            overflowed.store(true, Ordering::Release);
            true
        }
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    }
}

async fn cancel_slot(slot: WatchSlot) {
    let _ignored = slot.cancel.send(());
    let _ignored = timeout(Duration::from_secs(2), slot.task).await;
    tracing::debug!("canceled Watchman subscription");
}

async fn cancel_slots(slots: HashMap<u64, WatchSlot>) {
    for slot in slots.into_values() {
        cancel_slot(slot).await;
    }
}

impl Backend for WatchmanBackend {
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

    #[test]
    fn full_watchman_event_channel_requests_a_conservative_rescan() {
        let (event_tx, _events) = mpsc::channel(1);
        event_tx
            .try_send((None, BackendEvent::Changed(PathBuf::from("already-queued"))))
            .expect("fill event channel");
        let overflowed = AtomicBool::new(false);
        let failed = AtomicBool::new(false);

        assert!(queue_event(
            &event_tx,
            &overflowed,
            &failed,
            (
                Some(BackendWatch(1)),
                BackendEvent::Changed(PathBuf::from("dropped"))
            ),
        ));
        assert!(overflowed.load(Ordering::Acquire));
        assert!(!failed.load(Ordering::Acquire));
    }

    #[test]
    fn terminal_loss_is_not_hidden_by_a_full_watchman_event_channel() {
        let (event_tx, _events) = mpsc::channel(1);
        event_tx
            .try_send((None, BackendEvent::Changed(PathBuf::from("already-queued"))))
            .expect("fill event channel");
        let overflowed = AtomicBool::new(false);
        let failed = AtomicBool::new(false);

        assert!(queue_event(
            &event_tx,
            &overflowed,
            &failed,
            (Some(BackendWatch(1)), BackendEvent::Failed),
        ));
        assert!(!overflowed.load(Ordering::Acquire));
        assert!(failed.load(Ordering::Acquire));
    }
}
