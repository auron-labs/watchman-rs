use std::collections::HashMap;
use std::path::PathBuf;

use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{Duration, sleep, timeout};
use watchman_client::fields::NameOnly;
use watchman_client::pdu::{SubscribeRequest, SyncTimeout};
use watchman_client::{CanonicalPath, Client, Connector, SubscriptionData};

use crate::backend::{
    Backend, BackendEvent, BackendLimits, BackendWatch, TaggedBackendEvent, WatchRequest,
    backend_error, nearest_existing_dir,
};
use crate::event_queue::{EventQueue, EventSink};
use crate::protocol::ProtocolError;

/// Watchman subscription backend. Each physical watch owns a pump task which
/// translates Watchman unilateral messages to the common backend event stream.
pub struct WatchmanBackend {
    client: Client,
    connector: Connector,
    queue: EventQueue,
    watches: HashMap<u64, WatchSlot>,
    next: u64,
    recovery_delays: Vec<Duration>,
    recovery_connect_timeout: Duration,
}

struct WatchSlot {
    request: WatchRequest,
    joined_after: u64,
    cancel: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl WatchmanBackend {
    pub async fn connect(
        connector: Connector,
        limits: BackendLimits,
    ) -> Result<Self, ProtocolError> {
        let client = connector.clone().connect().await.map_err(|error| {
            tracing::debug!(%error, "Watchman connection failed");
            ProtocolError::Backend
        })?;
        client.version().await.map_err(|error| {
            tracing::debug!(%error, "Watchman version probe failed");
            ProtocolError::Backend
        })?;
        Ok(Self {
            client,
            connector,
            queue: EventQueue::new(),
            watches: HashMap::new(),
            next: 1,
            recovery_delays: limits.recovery_delays,
            recovery_connect_timeout: limits.recovery_connect_timeout,
        })
    }

    async fn recover(&mut self) -> Result<(), ProtocolError> {
        let requests: Vec<_> = self
            .watches
            .iter()
            .map(|(&id, slot)| (id, slot.request.clone()))
            .collect();
        self.cancel_all().await;
        for delay in self.recovery_delays.clone() {
            sleep(delay).await;
            tracing::debug!(
                backoff_ms = delay.as_millis(),
                "retrying Watchman connection"
            );
            let connect_timeout = self.recovery_connect_timeout;
            let Ok(Ok(client)) = timeout(connect_timeout, self.connector.clone().connect()).await
            else {
                continue;
            };
            let Ok(Ok(_)) = timeout(connect_timeout, client.version()).await else {
                continue;
            };
            let mut replacement = HashMap::new();
            let mut failed = false;
            for (id, request) in requests.iter().cloned() {
                let Some(recovery_path) = nearest_existing_dir(&request.path)
                    .and_then(|ancestor| std::fs::canonicalize(ancestor).ok())
                else {
                    failed = true;
                    break;
                };
                // Fall back only for this subscription attempt. Keep the
                // original target in the replacement slot so later recovery
                // retries also monitor its eventual recreation.
                let subscription_request = WatchRequest {
                    path: recovery_path,
                    ..request.clone()
                };
                let joined_after = self.event_generation();
                if let Ok((_, cancel, task)) = subscribe(
                    client.clone(),
                    self.queue.sink(),
                    BackendWatch(id),
                    subscription_request,
                )
                .await
                {
                    replacement.insert(
                        id,
                        WatchSlot {
                            request,
                            joined_after,
                            cancel,
                            task,
                        },
                    );
                } else {
                    failed = true;
                    break;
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
}

async fn subscribe(
    client: Client,
    sink: EventSink,
    watch: BackendWatch,
    request: WatchRequest,
) -> Result<(PathBuf, oneshot::Sender<()>, JoinHandle<()>), ProtocolError> {
    let canonical =
        CanonicalPath::canonicalize(&request.path).map_err(|_| ProtocolError::InvalidPath)?;
    let canonical_path = canonical.clone().into_path_buf();
    let root = client
        .resolve_root(canonical)
        .await
        .map_err(backend_error("resolve Watchman root"))?;
    let (subscription, _response) = client
        .subscribe::<NameOnly>(&root, SubscribeRequest::default())
        .await
        .map_err(backend_error("subscribe to Watchman root"))?;
    tracing::debug!(watch_root = %root.path().display(), "started Watchman subscription");
    // A subscription response confirms registration, but not necessarily that
    // the underlying watcher has observed its first event. A synchronized
    // clock writes and observes a cookie, making `START`'s later `OK` a real
    // monitoring-activation boundary rather than a best-effort one.
    client
        .clock(&root, SyncTimeout::Default)
        .await
        .map_err(backend_error("synchronize Watchman clock"))?;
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
                            && !sink.send(
                                Some(watch),
                                BackendEvent::RescanRequired(root_path.clone()),
                            )
                        {
                            return;
                        }
                        for file in batch.files.unwrap_or_default() {
                            let path = file.name.into_inner();
                            if !sink.send(Some(watch), BackendEvent::Changed(root_path.join(path))) {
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
                        let _ignored = sink.send(Some(watch), BackendEvent::Failed);
                        return;
                    }
                }
            }
        }
    });
    Ok((canonical_path, cancel_tx, task))
}

/// Whether an event is a terminal failure tagged with a watch the backend no
/// longer owns, or produced before its subscription was replaced during
/// recovery. It must be dropped rather than trigger recovery or surface
/// globally.
fn is_dead_watch_failure(watches: &HashMap<u64, WatchSlot>, event: &TaggedBackendEvent) -> bool {
    matches!(event.event, BackendEvent::Failed)
        && event.watch.is_some_and(|watch| {
            watches
                .get(&watch.0)
                .is_none_or(|slot| event.generation < slot.joined_after)
        })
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
        self.queue.generation()
    }

    async fn next_event(&mut self) -> Option<TaggedBackendEvent> {
        let watches = &self.watches;
        let event = self
            .queue
            .next(|failure| is_dead_watch_failure(watches, failure))
            .await?;
        if !matches!(event.event, BackendEvent::Failed) {
            return Some(event);
        }
        tracing::warn!("Watchman subscription ended; attempting bounded recovery");
        // Recovery takes every subscription out of `watches` before rebuilding
        // them, so it must not be cancelled midway. The caller polls this
        // future inside `select!` and would drop it on the next command;
        // blocking runs recovery to completion instead.
        let recovered = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(self.recover())
        });
        if recovered.is_ok() {
            // The connection gap is inherently uncertain. Conservatively
            // rescan every replica instead of relying on the first batch from
            // a replacement subscription.
            Some(
                self.queue
                    .global(BackendEvent::RescanRequired(PathBuf::new())),
            )
        } else {
            tracing::error!("Watchman recovery exhausted; helper will terminate");
            Some(self.queue.global(BackendEvent::Failed))
        }
    }

    async fn watch(&mut self, request: WatchRequest) -> Result<BackendWatch, ProtocolError> {
        let id = self.next;
        self.next = self.next.saturating_add(1);
        let joined_after = self.event_generation();
        let (canonical_path, cancel, task) = subscribe(
            self.client.clone(),
            self.queue.sink(),
            BackendWatch(id),
            request.clone(),
        )
        .await?;
        self.watches.insert(
            id,
            WatchSlot {
                request: WatchRequest {
                    path: canonical_path,
                    ..request
                },
                joined_after,
                cancel,
                task,
            },
        );
        Ok(BackendWatch(id))
    }

    async fn unwatch(&mut self, watch: BackendWatch) -> Result<(), ProtocolError> {
        if let Some(slot) = self.watches.remove(&watch.0) {
            cancel_slot(slot).await;
        }
        Ok(())
    }

    async fn shutdown(&mut self) -> Result<(), ProtocolError> {
        self.cancel_all().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failure(watch: u64, generation: u64) -> TaggedBackendEvent {
        TaggedBackendEvent {
            watch: Some(BackendWatch(watch)),
            generation,
            event: BackendEvent::Failed,
        }
    }

    /// Slots only need their join generation; the pump task has already ended.
    fn slots(entries: &[(u64, u64)]) -> HashMap<u64, WatchSlot> {
        entries
            .iter()
            .map(|&(id, joined_after)| {
                let (cancel, _) = oneshot::channel();
                let slot = WatchSlot {
                    request: WatchRequest {
                        logical_id: 1,
                        generation: 1,
                        path: PathBuf::from("/watched"),
                    },
                    joined_after,
                    cancel,
                    task: tokio::spawn(async {}),
                };
                (id, slot)
            })
            .collect()
    }

    #[tokio::test]
    async fn a_failure_is_dead_once_its_watch_is_removed_or_replaced() {
        let watches = slots(&[(7, 2)]);

        // The watch was removed after the failure was produced.
        assert!(is_dead_watch_failure(&watches, &failure(1, 5)));
        // A replacement subscription rejects failures produced before it joined.
        assert!(is_dead_watch_failure(&watches, &failure(7, 1)));
        assert!(!is_dead_watch_failure(&watches, &failure(7, 2)));
    }

    #[tokio::test]
    async fn only_failures_tagged_with_a_watch_can_be_dead() {
        let watches = slots(&[]);
        let changed = TaggedBackendEvent {
            watch: Some(BackendWatch(1)),
            generation: 1,
            event: BackendEvent::Changed("path".into()),
        };

        assert!(!is_dead_watch_failure(&watches, &changed));
        assert!(!is_dead_watch_failure(
            &watches,
            &TaggedBackendEvent {
                watch: None,
                generation: 1,
                event: BackendEvent::Failed,
            }
        ));
    }
}
