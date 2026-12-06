use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{Duration, sleep, timeout};
use watchman_client::fields::NameOnly;
use watchman_client::pdu::{Clock, SubscribeRequest, SyncTimeout};
use watchman_client::{CanonicalPath, Client, Connector, SubscriptionData};

use crate::backend::{
    Backend, BackendEvent, BackendWatch, TaggedBackendEvent, backend_error, nearest_existing_dir,
};
use crate::event_queue::{EventSink, WatchSet};
use crate::protocol::ProtocolError;

/// How a lost Watchman connection is retried.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecoveryLimits {
    /// One reconnect attempt per entry, after sleeping that long, before the
    /// backend reports terminal failure.
    pub delays: Vec<Duration>,
    /// Bound on each connect-plus-version probe, including the first one.
    pub connect_timeout: Duration,
}

impl Default for RecoveryLimits {
    fn default() -> Self {
        Self {
            delays: vec![
                Duration::from_millis(100),
                Duration::from_millis(500),
                Duration::from_secs(2),
            ],
            connect_timeout: Duration::from_secs(2),
        }
    }
}

/// Bound on cancelling a Watchman subscription once its pump is told to stop.
const SUBSCRIPTION_CANCEL_TIMEOUT: Duration = Duration::from_secs(1);
/// Bound on a pump task exiting after cancellation before it is aborted.
const PUMP_STOP_TIMEOUT: Duration = Duration::from_secs(2);

/// Watchman subscription backend with one pump task per physical watch.
pub struct WatchmanBackend {
    client: Client,
    connector: Connector,
    watches: WatchSet<WatchSlot>,
    limits: RecoveryLimits,
    /// A reconnect in progress. It is polled by `next_event`, which a caller
    /// may drop between polls, so it lives here rather than in that future.
    recovery: Option<Recovery>,
}

struct WatchSlot {
    path: PathBuf,
    cancel: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

type Recovery = Pin<Box<dyn Future<Output = Option<Recovered>> + Send>>;

struct Recovered {
    client: Client,
    watches: HashMap<BackendWatch, WatchSlot>,
    live_from: u64,
}

impl WatchmanBackend {
    pub async fn connect(
        connector: Connector,
        limits: RecoveryLimits,
    ) -> Result<Self, ConnectError> {
        let client = connect_client(&connector, limits.connect_timeout).await?;
        Ok(Self {
            client,
            connector,
            watches: WatchSet::new(),
            limits,
            recovery: None,
        })
    }

    fn begin_recovery(&mut self) {
        self.recovery = Some(Box::pin(recover(
            self.connector.clone(),
            self.limits.clone(),
            self.watches.sink(),
            self.watches.take_all(),
        )));
    }

    /// Run a reconnect in progress to its end and queue its outcome: a
    /// whole-replica rescan, because the gap is inherently uncertain, or a
    /// terminal failure once the schedule is exhausted.
    async fn finish_recovery(&mut self) {
        let Some(recovery) = self.recovery.as_mut() else {
            return;
        };
        let outcome = recovery.await;
        self.recovery = None;
        let sink = self.watches.sink();
        if let Some(recovered) = outcome {
            self.client = recovered.client;
            self.watches
                .replace_all(recovered.watches, recovered.live_from);
            tracing::warn!("Watchman recovery succeeded; scheduling conservative rescan");
            let _ignored = sink.send(None, BackendEvent::RescanRequired(PathBuf::new()));
        } else {
            tracing::error!("Watchman recovery exhausted; helper will terminate");
            let _ignored = sink.send(None, BackendEvent::Failed);
        }
    }
}

/// Why connecting to Watchman failed. Callers choose the log level: `auto`
/// mode expects it when Watchman is not installed.
#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error(transparent)]
    Client(#[from] watchman_client::Error),
    #[error("timed out")]
    TimedOut,
}

/// Connect and probe the version.
async fn connect_client(connector: &Connector, limit: Duration) -> Result<Client, ConnectError> {
    let probe = async {
        let client = connector.clone().connect().await?;
        client.version().await?;
        Ok::<_, watchman_client::Error>(client)
    };
    timeout(limit, probe)
        .await
        .map_err(|_| ConnectError::TimedOut)?
        .map_err(ConnectError::from)
}

/// Replace every subscription on a fresh connection, retrying on the
/// configured schedule. The old pumps are stopped first so that
/// `Recovered::live_from` separates their leftover events from the new ones.
async fn recover(
    connector: Connector,
    limits: RecoveryLimits,
    sink: EventSink,
    old: HashMap<BackendWatch, WatchSlot>,
) -> Option<Recovered> {
    let targets: Vec<_> = old
        .iter()
        .map(|(&watch, slot)| (watch, slot.path.clone()))
        .collect();
    cancel_slots(old).await;
    let ((client, watches), live_from) = retry_on_schedule(limits.delays, &sink, || async {
        let client = connect_client(&connector, limits.connect_timeout)
            .await
            .map_err(|error| tracing::warn!(%error, "Watchman reconnection failed"))
            .ok()?;
        let watches = resubscribe(&client, &sink, &targets).await?;
        Some((client, watches))
    })
    .await?;
    Some(Recovered {
        client,
        watches,
        live_from,
    })
}

/// Run `attempt` after each delay until one succeeds, returning its value with
/// the generation read just before that attempt. An attempt must stop its own
/// partial work before failing, so a failure it queued is older than the next
/// attempt's generation and is dropped as late rather than read as live.
async fn retry_on_schedule<T, Fut>(
    delays: Vec<Duration>,
    sink: &EventSink,
    mut attempt: impl FnMut() -> Fut,
) -> Option<(T, u64)>
where
    Fut: Future<Output = Option<T>>,
{
    for delay in delays {
        sleep(delay).await;
        tracing::debug!(
            backoff_ms = delay.as_millis(),
            "retrying Watchman connection"
        );
        let live_from = sink.generation();
        if let Some(value) = attempt().await {
            return Some((value, live_from));
        }
    }
    None
}

/// Subscribe every target, or none. A deleted target falls back to its
/// nearest existing ancestor for this attempt only; the slot keeps the
/// original path so later recoveries also pick up its recreation.
async fn resubscribe(
    client: &Client,
    sink: &EventSink,
    targets: &[(BackendWatch, PathBuf)],
) -> Option<HashMap<BackendWatch, WatchSlot>> {
    let mut slots = HashMap::new();
    for (watch, path) in targets {
        let subscribed = match nearest_existing_dir(path) {
            Some(ancestor) => subscribe(client.clone(), sink.clone(), *watch, ancestor).await,
            None => Err(ProtocolError::InvalidPath),
        };
        let Ok(slot) = subscribed else {
            cancel_slots(slots).await;
            return None;
        };
        slots.insert(
            *watch,
            WatchSlot {
                path: path.clone(),
                ..slot
            },
        );
    }
    Some(slots)
}

async fn subscribe(
    client: Client,
    sink: EventSink,
    watch: BackendWatch,
    path: &Path,
) -> Result<WatchSlot, ProtocolError> {
    let canonical = CanonicalPath::canonicalize(path).map_err(|_| ProtocolError::InvalidPath)?;
    let canonical_path = canonical.clone().into_path_buf();
    let root = client
        .resolve_root(canonical)
        .await
        .map_err(backend_error("resolve Watchman root"))?;
    // A synchronized clock writes and observes a cookie, so the watcher is
    // live from this point. Subscribing from it reports exactly the changes
    // after it, making `START`'s later `OK` a real monitoring-activation
    // boundary. Without `since`, the first delivery would list every existing
    // file and send Unison into another full scan.
    let since = client
        .clock(&root, SyncTimeout::Default)
        .await
        .map_err(backend_error("synchronize Watchman clock"))?;
    let (subscription, _response) = client
        .subscribe::<NameOnly>(
            &root,
            SubscribeRequest {
                since: Some(Clock::Spec(since)),
                ..SubscribeRequest::default()
            },
        )
        .await
        .map_err(backend_error("subscribe to Watchman root"))?;
    tracing::debug!(watch_root = %root.path().display(), "started Watchman subscription");
    let root_path = root.path();
    let (cancel_tx, mut cancel_rx) = oneshot::channel();
    let task = tokio::spawn(async move {
        let mut subscription = subscription;
        loop {
            tokio::select! {
                _ = &mut cancel_rx => {
                    let _ignored = timeout(SUBSCRIPTION_CANCEL_TIMEOUT, subscription.cancel()).await;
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
    Ok(WatchSlot {
        path: canonical_path,
        cancel: cancel_tx,
        task,
    })
}

async fn cancel_slot(mut slot: WatchSlot) {
    let _ignored = slot.cancel.send(());
    if timeout(PUMP_STOP_TIMEOUT, &mut slot.task).await.is_err() {
        slot.task.abort();
        let _ignored = slot.task.await;
    }
    tracing::debug!("canceled Watchman subscription");
}

async fn cancel_slots(slots: HashMap<BackendWatch, WatchSlot>) {
    for slot in slots.into_values() {
        cancel_slot(slot).await;
    }
}

impl Backend for WatchmanBackend {
    fn event_generation(&self) -> u64 {
        self.watches.generation()
    }

    async fn next_event(&mut self) -> Option<TaggedBackendEvent> {
        loop {
            self.finish_recovery().await;
            let event = self.watches.next().await?;
            // Only a watch's own failure triggers recovery. A global one is
            // the outcome of an exhausted recovery.
            if event.watch.is_none() || !matches!(event.event, BackendEvent::Failed) {
                return Some(event);
            }
            tracing::warn!("Watchman subscription ended; attempting bounded recovery");
            self.begin_recovery();
        }
    }

    async fn watch(&mut self, path: PathBuf) -> Result<BackendWatch, ProtocolError> {
        self.finish_recovery().await;
        let watch = self.watches.allocate();
        let slot = subscribe(self.client.clone(), self.watches.sink(), watch, &path).await?;
        self.watches.insert(watch, slot);
        Ok(watch)
    }

    async fn unwatch(&mut self, watch: BackendWatch) -> Result<(), ProtocolError> {
        self.finish_recovery().await;
        if let Some(slot) = self.watches.remove(watch) {
            cancel_slot(slot).await;
        }
        Ok(())
    }

    async fn shutdown(&mut self) -> Result<(), ProtocolError> {
        // Dropping a slot's cancel sender also stops its pump.
        self.recovery = None;
        cancel_slots(self.watches.take_all()).await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A subscription of a failed attempt can report its own end before that
    /// attempt is abandoned; the later successful attempt must not treat it as
    /// a new failure.
    #[tokio::test]
    async fn a_failure_queued_by_an_abandoned_attempt_is_not_live_after_a_later_success() {
        let watch = BackendWatch(1);
        let mut set = WatchSet::<u8>::new();
        set.insert(watch, 0);
        let sink = set.sink();
        set.take_all();

        let mut attempts = 0;
        let (watches, live_from) = retry_on_schedule(vec![Duration::ZERO; 2], &sink, || {
            attempts += 1;
            let first = attempts == 1;
            let sink = sink.clone();
            async move {
                if first {
                    assert!(sink.send(Some(watch), BackendEvent::Failed));
                    return None;
                }
                Some(HashMap::from([(watch, 1)]))
            }
        })
        .await
        .expect("second attempt succeeds");
        set.replace_all(watches, live_from);
        assert!(sink.send(Some(watch), BackendEvent::Changed("fresh".into())));

        assert_eq!(
            set.next().await.map(|tagged| tagged.event),
            Some(BackendEvent::Changed("fresh".into()))
        );
    }
}
