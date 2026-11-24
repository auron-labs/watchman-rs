/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use serde_bser::frame::Limits;
use std::marker::PhantomData;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

pub use serde_bser::value::Value;
use tokio::sync::mpsc::Receiver;
use tokio::sync::mpsc::Sender;

use crate::error::ConnectionLost;
use crate::error::Error;
use crate::fields::NameOnly;
use crate::fields::QueryFieldList;
use crate::pdu::{
    ClockRequest, ClockRequestParams, ClockResponse, ClockSpec, GetAssertedStatesRequest,
    GetAssertedStatesResponse, GetConfigRequest, GetConfigResponse, GetVersionResponse,
    QueryRequest, QueryRequestCommon, QueryResult, StateEnterLeaveParams, StateEnterLeaveRequest,
    StateEnterLeaveResponse, SubscribeCommand, SubscribeRequest, SubscribeResponse, SyncTimeout,
    TriggerCommand, TriggerDelCommand, TriggerDelResponse, TriggerListCommand, TriggerListResponse,
    TriggerRequest, TriggerResponse, Unsubscribe, UnsubscribeResponse, WatchListResponse,
    WatchProjectRequest, WatchProjectResponse, WatchmanConfig,
};
use crate::task::{
    ClientTask, SUBSCRIPTION_CHANNEL_CAPACITY, SendRequest, SubscriptionNotification, TaskItem,
};
use crate::transport::ReadWriteStream;

static SUB_ID: AtomicUsize = AtomicUsize::new(1);

#[derive(Debug, Clone)]
pub struct CanonicalPath(PathBuf);

impl CanonicalPath {
    pub fn canonicalize<P: AsRef<Path>>(path: P) -> Result<Self, std::io::Error> {
        dunce::canonicalize(path).map(Self)
    }

    /// Wrap a path the caller has already canonicalized.
    ///
    /// # Panics
    ///
    /// Panics when `path` is not absolute; use [`CanonicalPath::canonicalize`]
    /// for paths of unknown form.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "public signature predating the dunce-based simplification"
    )]
    pub fn with_canonicalized_path(path: PathBuf) -> Self {
        assert!(
            path.is_absolute(),
            "attempted to call \
             CanonicalPath::with_canonicalized_path on a non-canonical path! \
             You probably want to call CanonicalPath::canonicalize instead!"
        );
        Self(dunce::simplified(&path).to_path_buf())
    }

    pub fn into_path_buf(self) -> PathBuf {
        self.0
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedRoot {
    root: PathBuf,
    relative: Option<PathBuf>,
    watcher: String,
}

impl ResolvedRoot {
    pub fn watcher(&self) -> &str {
        self.watcher.as_str()
    }

    pub fn project_root(&self) -> &Path {
        &self.root
    }

    pub fn path(&self) -> PathBuf {
        if let Some(relative) = self.relative.as_ref() {
            self.root.join(relative)
        } else {
            self.root.clone()
        }
    }

    pub fn project_relative_path(&self) -> Option<&Path> {
        self.relative.as_ref().map(PathBuf::as_ref)
    }
}

#[derive(Clone)]
pub struct Client {
    request_tx: Sender<TaskItem>,
}

pub(crate) fn bunser<T>(buf: &[u8]) -> Result<T, Error>
where
    T: serde::de::DeserializeOwned,
{
    serde_bser::from_slice_with_limits(buf, Limits::RESPONSE)
        .map(|(value, _)| value)
        .map_err(|source| Error::Deserialize {
            source: source.into(),
            data: buf.to_vec(),
        })
}

impl Client {
    pub(crate) fn with_stream(stream: Box<dyn ReadWriteStream>) -> (Self, ClientTask) {
        let (request_tx, request_rx) = tokio::sync::mpsc::channel(128);
        (Self { request_tx }, ClientTask::new(stream, request_rx))
    }
}

#[expect(
    clippy::large_enum_variant,
    reason = "a notification carries a whole query result, and the other variants are rare"
)]
#[derive(Debug, Clone)]
pub enum SubscriptionData<F>
where
    F: serde::de::DeserializeOwned + std::fmt::Debug + Clone + QueryFieldList,
{
    Canceled,
    FilesChanged(QueryResult<F>),
    StateEnter {
        state_name: String,
        metadata: Option<Value>,
    },
    StateLeave {
        state_name: String,
        metadata: Option<Value>,
    },
}

pub struct Subscription<F>
where
    F: serde::de::DeserializeOwned + std::fmt::Debug + Clone + QueryFieldList,
{
    name: String,
    client: Client,
    root: ResolvedRoot,
    responses: Receiver<SubscriptionNotification>,
    canceled: bool,
    _phantom: PhantomData<F>,
}

impl<F> Subscription<F>
where
    F: serde::de::DeserializeOwned + std::fmt::Debug + Clone + QueryFieldList,
{
    pub fn name(&self) -> &str {
        &self.name
    }

    pub async fn next(&mut self) -> Result<SubscriptionData<F>, Error> {
        let msg = self
            .responses
            .recv()
            .await
            .ok_or(ConnectionLost::ClientTaskExited)?;

        match msg {
            SubscriptionNotification::Pdu(pdu) => {
                let response: QueryResult<F> = bunser(&pdu)?;

                if let Some(state_name) = response.state_enter {
                    Ok(SubscriptionData::StateEnter {
                        state_name,
                        metadata: response.state_metadata,
                    })
                } else if let Some(state_name) = response.state_leave {
                    Ok(SubscriptionData::StateLeave {
                        state_name,
                        metadata: response.state_metadata,
                    })
                } else {
                    Ok(SubscriptionData::FilesChanged(response))
                }
            }
            SubscriptionNotification::Canceled => {
                self.responses.close();
                self.canceled = true;
                Ok(SubscriptionData::Canceled)
            }
        }
    }

    pub async fn cancel(self) -> Result<(), Error> {
        if self.canceled {
            return Ok(());
        }
        let _: UnsubscribeResponse = self
            .client
            .generic_request(Unsubscribe("unsubscribe", self.root.root, self.name))
            .await?;
        Ok(())
    }
}

impl Client {
    /// Send an arbitrary request and decode the response as `Response`.
    ///
    /// A server error response becomes [`Error::WatchmanServerError`], except
    /// when `Response` is [`Value`], which returns every response unchanged.
    #[doc(hidden)]
    pub async fn generic_request<Request, Response>(
        &self,
        request: Request,
    ) -> Result<Response, Error>
    where
        Request: serde::Serialize + std::fmt::Debug,
        Response: serde::de::DeserializeOwned + 'static,
    {
        use serde::Deserialize;
        #[derive(Deserialize, Debug)]
        struct MaybeError {
            #[serde(default)]
            error: Option<String>,
        }

        let mut buf = vec![];
        serde_bser::serialize(&mut buf, &request).map_err(|source| Error::Serialize {
            source: source.into(),
        })?;

        let (tx, rx) = tokio::sync::oneshot::channel();
        self.request_tx
            .send(TaskItem::QueueRequest(SendRequest { buf, tx }))
            .await
            .map_err(|_| ConnectionLost::ClientTaskExited)?;

        let pdu_data = rx
            .await
            .map_err(|_| ConnectionLost::ClientTaskExited)?
            .map_err(ConnectionLost::Error)?;

        // A caller asking for a raw `Value` wants the response as the server sent
        // it, error responses included.
        if std::any::TypeId::of::<Response>() != std::any::TypeId::of::<Value>() {
            let maybe_err: MaybeError = bunser(&pdu_data)?;
            if let Some(message) = maybe_err.error {
                return Err(Error::WatchmanServerError {
                    message,
                    command: format!("{request:#?}"),
                });
            }
        }

        bunser(&pdu_data)
    }

    pub async fn version(&self) -> Result<GetVersionResponse, Error> {
        self.generic_request(&["version"]).await
    }

    pub async fn watch_list(&self) -> Result<WatchListResponse, Error> {
        self.generic_request(&["watch-list"]).await
    }

    pub async fn state_enter(
        &self,
        root: &ResolvedRoot,
        state_name: &str,
        sync_timeout: SyncTimeout,
        metadata: Option<Value>,
    ) -> Result<(), Error> {
        self.state_change("state-enter", root, state_name, sync_timeout, metadata)
            .await
    }

    pub async fn state_leave(
        &self,
        root: &ResolvedRoot,
        state_name: &str,
        sync_timeout: SyncTimeout,
        metadata: Option<Value>,
    ) -> Result<(), Error> {
        self.state_change("state-leave", root, state_name, sync_timeout, metadata)
            .await
    }

    async fn state_change(
        &self,
        command: &'static str,
        root: &ResolvedRoot,
        state_name: &str,
        sync_timeout: SyncTimeout,
        metadata: Option<Value>,
    ) -> Result<(), Error> {
        let request = StateEnterLeaveRequest(
            command,
            root.root.clone(),
            StateEnterLeaveParams {
                name: state_name,
                metadata,
                sync_timeout,
            },
        );

        let _response: StateEnterLeaveResponse = self.generic_request(request).await?;
        Ok(())
    }

    pub async fn resolve_root(&self, path: CanonicalPath) -> Result<ResolvedRoot, Error> {
        let response: WatchProjectResponse = self
            .generic_request(WatchProjectRequest("watch-project", path.0.clone()))
            .await?;

        Ok(ResolvedRoot {
            root: response.watch,
            relative: response.relative_path,
            watcher: response.watcher,
        })
    }

    pub async fn query<F>(
        &self,
        root: &ResolvedRoot,
        query: QueryRequestCommon,
    ) -> Result<QueryResult<F>, Error>
    where
        F: serde::de::DeserializeOwned + std::fmt::Debug + Clone + QueryFieldList + 'static,
    {
        let query = QueryRequest(
            "query",
            root.root.clone(),
            QueryRequestCommon {
                relative_root: root.relative.clone(),
                fields: F::field_list(),
                ..query
            },
        );

        self.generic_request(query).await
    }

    pub async fn subscribe<F>(
        &self,
        root: &ResolvedRoot,
        query: SubscribeRequest,
    ) -> Result<(Subscription<F>, SubscribeResponse), Error>
    where
        F: serde::de::DeserializeOwned + std::fmt::Debug + Clone + QueryFieldList,
    {
        let name = format!(
            "sub-[{}]-{}",
            std::env::args()
                .next()
                .unwrap_or_else(|| "<no-argv-0>".to_string()),
            SUB_ID.fetch_add(1, Ordering::Relaxed)
        );

        let query = SubscribeCommand(
            "subscribe",
            root.root.clone(),
            name.clone(),
            SubscribeRequest {
                relative_root: root.relative.clone(),
                fields: F::field_list(),
                ..query
            },
        );

        let (tx, responses) = tokio::sync::mpsc::channel(SUBSCRIPTION_CHANNEL_CAPACITY);

        self.request_tx
            .send(TaskItem::RegisterSubscription(name.clone(), tx))
            .await
            .map_err(|_| ConnectionLost::ClientTaskExited)?;

        let subscription = Subscription::<F> {
            name,
            client: self.clone(),
            root: root.clone(),
            responses,
            canceled: false,
            _phantom: PhantomData,
        };

        let response: SubscribeResponse = match self.generic_request(query).await {
            Ok(response) => response,
            Err(error) => {
                // A send failure means the task already exited and dropped its
                // routing state.
                let _ = self
                    .request_tx
                    .send(TaskItem::RemoveSubscription(subscription.name.clone()))
                    .await;
                return Err(error);
            }
        };

        Ok((subscription, response))
    }

    pub async fn glob(&self, root: &ResolvedRoot, globs: &[&str]) -> Result<Vec<PathBuf>, Error> {
        let response: QueryResult<NameOnly> = self
            .query(
                root,
                QueryRequestCommon {
                    glob: Some(globs.iter().map(|&s| s.to_string()).collect()),
                    ..Default::default()
                },
            )
            .await?;
        Ok(response
            .files
            .unwrap_or_default()
            .into_iter()
            .map(|f| f.name.into_inner())
            .collect())
    }

    pub async fn clock(
        &self,
        root: &ResolvedRoot,
        sync_timeout: SyncTimeout,
    ) -> Result<ClockSpec, Error> {
        let response: ClockResponse = self
            .generic_request(ClockRequest(
                "clock",
                root.root.clone(),
                ClockRequestParams { sync_timeout },
            ))
            .await?;
        Ok(response.clock)
    }

    pub async fn get_config(&self, root: &ResolvedRoot) -> Result<WatchmanConfig, Error> {
        let response: GetConfigResponse = self
            .generic_request(GetConfigRequest("get-config", root.root.clone()))
            .await?;
        Ok(response.config)
    }

    pub async fn register_trigger(
        &self,
        root: &ResolvedRoot,
        request: TriggerRequest,
    ) -> Result<TriggerResponse, Error> {
        self.generic_request(TriggerCommand("trigger", root.root.clone(), request))
            .await
    }

    pub async fn remove_trigger(
        &self,
        root: &ResolvedRoot,
        name: &str,
    ) -> Result<TriggerDelResponse, Error> {
        self.generic_request(TriggerDelCommand(
            "trigger-del",
            root.root.clone(),
            name.into(),
        ))
        .await
    }

    pub async fn list_triggers(&self, root: &ResolvedRoot) -> Result<TriggerListResponse, Error> {
        self.generic_request(TriggerListCommand("trigger-list", root.root.clone()))
            .await
    }

    pub async fn get_asserted_states(
        &self,
        root: &ResolvedRoot,
    ) -> Result<GetAssertedStatesResponse, Error> {
        self.generic_request(GetAssertedStatesRequest(
            "debug-get-asserted-states",
            root.root.clone(),
        ))
        .await
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex};
    use tokio::task::JoinHandle;
    use tokio::time::{Duration, timeout};

    use super::*;
    use crate::task::MAX_PENDING_SUBSCRIPTION_DATA;

    fn test_root() -> ResolvedRoot {
        ResolvedRoot {
            root: PathBuf::from("/root"),
            relative: None,
            watcher: "test".to_owned(),
        }
    }

    fn bser(value: serde_json::Value) -> Vec<u8> {
        serde_bser::serialize(Vec::new(), value).expect("serialize BSER")
    }

    fn files_changed_pdu(subscription: &str) -> Vec<u8> {
        bser(json!({
            "version": "0.1.0",
            "subscription": subscription,
            "unilateral": true,
            "clock": "c:1:1",
            "files": [],
        }))
    }

    /// A client wired to an in-memory server, plus the task that drives it.
    fn connect() -> (Client, DuplexStream, JoinHandle<()>) {
        let (stream, server) = duplex(4096);
        let (client, mut task) = Client::with_stream(Box::new(stream));
        (
            client,
            server,
            tokio::spawn(async move { task.run().await }),
        )
    }

    async fn read_request(server: &mut DuplexStream) -> serde_json::Value {
        let mut buf = Vec::new();
        loop {
            if let Some(len) =
                serde_bser::frame::complete_frame_len(&buf, Limits::RESPONSE).expect("valid frame")
            {
                return serde_bser::from_slice(&buf[..len]).expect("decode request");
            }
            let mut chunk = [0; 1024];
            let read = server.read(&mut chunk).await.expect("read request");
            assert!(read > 0, "client closed before sending a request");
            buf.extend_from_slice(&chunk[..read]);
        }
    }

    async fn respond(server: &mut DuplexStream, response: serde_json::Value) {
        server.write_all(&bser(response)).await.expect("respond");
    }

    /// Subscribes against the in-memory server; returns the subscription and
    /// the name the client chose.
    async fn subscribe(
        client: &Client,
        server: &mut DuplexStream,
    ) -> (Subscription<NameOnly>, String) {
        let serve = async {
            let request = read_request(server).await;
            let name = request[2].as_str().expect("subscription name").to_owned();
            respond(
                server,
                json!({"version": "1", "subscribe": name, "clock": "c:1:1"}),
            )
            .await;
            name
        };
        let root = test_root();
        let (result, name) = tokio::join!(
            client.subscribe::<NameOnly>(&root, SubscribeRequest::default()),
            serve
        );
        (result.expect("subscribe").0, name)
    }

    #[test]
    fn error_is_send_sync_and_static() {
        fn assert_bounds<T: std::error::Error + Sync + Send + 'static>() {}
        assert_bounds::<Error>();
    }

    #[tokio::test]
    async fn invalid_frames_fail_the_pending_request() {
        let (client, mut server, _task) = connect();
        let serve = async {
            read_request(&mut server).await;
            server.write_all(&[0; 10]).await.expect("write garbage");
        };
        let (result, ()) = tokio::join!(client.version(), serve);

        match result {
            Err(Error::ConnectionLost(ConnectionLost::Error(message))) => {
                assert!(message.contains("deserialize"), "{message}");
            }
            other => panic!("expected a lost connection, got {other:?}"),
        }
    }

    /// The request limits protect a daemon from its clients; a client reads
    /// whatever its own server sends.
    #[tokio::test]
    async fn responses_beyond_the_request_limits_are_decoded() {
        let over_frame = "x".repeat(serde_bser::frame::MAX_FRAME_BYTES + 1);
        let over_items = vec![0; serde_bser::frame::MAX_REQUEST_ITEMS + 1];
        for padding in [json!(over_frame), json!(over_items)] {
            let (client, mut server, _task) = connect();
            let serve = async {
                read_request(&mut server).await;
                respond(&mut server, json!({"version": "1.2.3", "padding": padding})).await;
            };
            let (version, ()) = tokio::join!(client.version(), serve);
            assert_eq!(version.expect("large response").version, "1.2.3");
        }
    }

    #[tokio::test]
    async fn cancel_after_server_cancellation_sends_nothing() {
        let (client, mut server, task) = connect();
        let (mut subscription, name) = subscribe(&client, &mut server).await;

        server
            .write_all(&bser(
                json!({"unilateral": true, "subscription": name, "canceled": true}),
            ))
            .await
            .expect("send cancellation");
        assert!(matches!(
            subscription.next().await.expect("cancellation"),
            SubscriptionData::Canceled
        ));
        timeout(Duration::from_secs(5), subscription.cancel())
            .await
            .expect("cancel must not wait for a response")
            .expect("cancellation is idempotent");

        drop(client);
        task.await.expect("task joined");
        let mut unsent = Vec::new();
        server.read_to_end(&mut unsent).await.expect("read to EOF");
        assert!(unsent.is_empty(), "client sent {} bytes", unsent.len());
    }

    #[tokio::test]
    async fn subscription_overflow_cancels_after_accepted_notifications_drain() {
        let (client, mut server, _task) = connect();
        let (mut subscription, name) = subscribe(&client, &mut server).await;

        // The `version` response comes after every notification on the wire,
        // so once it arrives the task has routed all of them.
        let serve = async {
            let pdu = files_changed_pdu(&name);
            for _ in 0..=MAX_PENDING_SUBSCRIPTION_DATA {
                server.write_all(&pdu).await.expect("send notification");
            }
            read_request(&mut server).await;
            respond(&mut server, json!({"version": "1.2.3"})).await;
        };
        let (version, ()) = tokio::join!(client.version(), serve);
        version.expect("version");

        for _ in 0..MAX_PENDING_SUBSCRIPTION_DATA {
            assert!(matches!(
                subscription.next().await.expect("accepted notification"),
                SubscriptionData::FilesChanged(_)
            ));
        }
        assert!(matches!(
            subscription.next().await.expect("overflow cancellation"),
            SubscriptionData::Canceled
        ));
    }

    #[tokio::test]
    async fn connection_loss_fails_requests_and_cancels_subscriptions() {
        let (client, mut server, _task) = connect();
        let (mut subscription, _) = subscribe(&client, &mut server).await;

        let serve = async {
            read_request(&mut server).await;
            drop(server);
        };
        let (result, ()) = tokio::join!(client.version(), serve);

        assert!(matches!(result, Err(Error::ConnectionLost(_))));
        assert!(matches!(
            subscription.next().await.expect("terminal notification"),
            SubscriptionData::Canceled
        ));
    }

    #[tokio::test]
    async fn concurrent_requests_get_their_own_responses_amid_notifications() {
        let (client, mut server, _task) = connect();
        let (mut subscription, name) = subscribe(&client, &mut server).await;

        // The client writes the second request only after the first response
        // arrives, so the server sees one request at a time.
        let serve = async {
            for _ in 0..2 {
                let response = match read_request(&mut server).await[0].as_str() {
                    Some("version") => json!({"version": "1.2.3"}),
                    Some("watch-list") => json!({"roots": ["/a", "/b"]}),
                    other => panic!("unexpected request {other:?}"),
                };
                server
                    .write_all(&files_changed_pdu(&name))
                    .await
                    .expect("send notification");
                respond(&mut server, response).await;
            }
        };
        let (version, roots, ()) = tokio::join!(client.version(), client.watch_list(), serve);

        assert_eq!(version.expect("version").version, "1.2.3");
        assert_eq!(roots.expect("watch-list").roots.len(), 2);
        for _ in 0..2 {
            assert!(matches!(
                subscription.next().await.expect("notification"),
                SubscriptionData::FilesChanged(_)
            ));
        }
    }

    #[tokio::test]
    async fn failed_subscribe_surfaces_the_server_error() {
        let (client, mut server, _task) = connect();
        let serve = async {
            read_request(&mut server).await;
            respond(
                &mut server,
                json!({"version": "1", "error": "no such root"}),
            )
            .await;
        };
        let root = test_root();
        let (result, ()) = tokio::join!(
            client.subscribe::<NameOnly>(&root, SubscribeRequest::default()),
            serve
        );
        assert!(matches!(result, Err(Error::WatchmanServerError { .. })));
    }

    #[tokio::test]
    async fn task_ends_when_every_client_handle_drops() {
        let (client, _server, task) = connect();
        drop(client);
        timeout(Duration::from_secs(5), task)
            .await
            .expect("task should stop")
            .expect("task joined");
    }

    #[tokio::test]
    async fn task_ends_when_an_idle_server_closes_the_connection() {
        let (_client, server, task) = connect();
        drop(server);
        timeout(Duration::from_secs(5), task)
            .await
            .expect("task should stop")
            .expect("task joined");
    }
}
