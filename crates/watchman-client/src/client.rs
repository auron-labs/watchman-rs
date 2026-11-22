/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! This module provides a client to the watchman file watching service.
//!
//! Start with the [Connector](struct.Connector.html) struct and use
//! it to connect and return a [Client](struct.Client.html) struct,
//! [Client::resolve_root](struct.Client.html#method.resolve_root) to
//! resolve a path and initiate a watch, and then
//! [Client::query](struct.Client.html#method.query) to perform
//! a query, or [Client::subscribe](struct.Client.html#method.subscribe)
//! to subscribe to file changes in real time.
//!
//! This example shows how to connect and expand a glob from the
//! current working directory:
//!
//! ```no_run
//! use watchman_client::prelude::*;
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let mut client = Connector::new().connect().await?;
//!     let resolved = client
//!         .resolve_root(CanonicalPath::canonicalize(".")?)
//!         .await?;
//!
//!     let files = client.glob(&resolved, &["**/*.rs"]).await?;
//!     println!("files: {:#?}", files);
//!     Ok(())
//! }
//! ```

use std::collections::HashMap;
use std::collections::VecDeque;
use std::marker::PhantomData;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use bytes::Bytes;
use bytes::BytesMut;
use futures::future::FutureExt;
use futures::stream::StreamExt;
pub use serde_bser::value::Value;
use thiserror::Error;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::mpsc::Receiver;
use tokio::sync::mpsc::Sender;
use tokio::sync::mpsc::error::TrySendError;
use tokio_util::codec::Decoder;
use tokio_util::codec::FramedRead;

use crate::fields::NameOnly;
use crate::fields::QueryFieldList;
use crate::pdu::{
    ClockRequest, ClockRequestParams, ClockResponse, ClockSpec, GetAssertedStatesRequest,
    GetAssertedStatesResponse, GetConfigRequest, GetConfigResponse, GetSockNameResponse,
    GetVersionResponse, QueryRequest, QueryRequestCommon, QueryResult, StateEnterLeaveParams,
    StateEnterLeaveRequest, StateEnterLeaveResponse, SubscribeCommand, SubscribeRequest,
    SubscribeResponse, SyncTimeout, TriggerCommand, TriggerDelCommand, TriggerDelResponse,
    TriggerListCommand, TriggerListResponse, TriggerRequest, TriggerResponse, Unsubscribe,
    UnsubscribeResponse, WatchListResponse, WatchProjectRequest, WatchProjectResponse,
    WatchmanConfig,
};
use crate::transport;
use crate::transport::ReadWriteStream;

static SUB_ID: AtomicUsize = AtomicUsize::new(1);
const MAX_PENDING_SUBSCRIPTION_DATA: usize = 256;
const SUBSCRIPTION_CHANNEL_CAPACITY: usize = MAX_PENDING_SUBSCRIPTION_DATA + 1;

#[derive(Error)]
pub enum ConnectionLost {
    #[error("Client task exited")]
    ClientTaskExited,

    #[error("Client task failed")]
    Error(String),
}

impl std::fmt::Debug for ConnectionLost {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ClientTaskExited => formatter.write_str("ClientTaskExited"),
            Self::Error(_) => formatter.write_str("ClientTaskFailed"),
        }
    }
}

#[derive(Error)]
pub enum Error {
    #[error("Unsupported platform: {0}")]
    UnsupportedPlatform(&'static str),

    #[error("Failed to connect to Watchman")]
    ConnectionError(tokio::io::Error),

    #[error("Lost connection to watchman")]
    ConnectionLost(#[from] ConnectionLost),

    #[error("Watchman connection discovery failed")]
    ConnectionDiscovery {
        /// The executable used for discovery. This remains available to callers
        /// for targeted diagnostics, but is intentionally not rendered by this
        /// error's `Display` or `Debug` implementations.
        watchman_path: PathBuf,
        /// A stable, payload-free summary of the failure.
        reason: String,
        /// The command's exit status, when the command was successfully
        /// started. A spawn failure has no exit status.
        status: Option<ExitStatus>,
        /// The command's stderr, retained for callers that need diagnostics.
        /// It is intentionally not rendered by this error's `Display` or
        /// `Debug` implementations.
        stderr: String,
    },
    #[error("The Watchman server reported an error")]
    WatchmanServerError { message: String, command: String },
    #[error("The Watchman server did not return `{fieldname}`")]
    MissingField {
        fieldname: &'static str,
        command: String,
        response: String,
    },

    #[error("Failed to deserialize a Watchman response")]
    Deserialize {
        data: Vec<u8>,
        #[source]
        source: anyhow::Error,
    },

    #[error("Serialization error")]
    Serialize {
        #[source]
        source: anyhow::Error,
    },

    #[error("Failed to connect to Watchman")]
    Connect {
        endpoint: PathBuf,
        #[source]
        source: Box<std::io::Error>,
    },
}

impl std::fmt::Debug for Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Errors often hold protocol bytes, server messages, or a path copied
        // from the environment. Keep those values available as typed fields,
        // but do not leak them through routine diagnostics.
        match self {
            Self::UnsupportedPlatform(platform) => formatter
                .debug_tuple("UnsupportedPlatform")
                .field(platform)
                .finish(),
            Self::ConnectionError(error) => formatter
                .debug_struct("ConnectionError")
                .field("kind", &error.kind())
                .finish(),
            Self::ConnectionLost(error) => formatter
                .debug_tuple("ConnectionLost")
                .field(error)
                .finish(),
            Self::ConnectionDiscovery { status, .. } => formatter
                .debug_struct("ConnectionDiscovery")
                .field("status", status)
                .finish(),
            Self::WatchmanServerError { .. } => formatter.write_str("WatchmanServerError"),
            Self::MissingField { .. } => formatter.write_str("MissingField"),
            Self::Deserialize { .. } => formatter.write_str("Deserialize"),
            Self::Serialize { .. } => formatter.write_str("Serialize"),
            Self::Connect { .. } => formatter.write_str("Connect"),
        }
    }
}

/// A platform-native Watchman connection endpoint.
///
/// Watchman uses Unix domain sockets on Unix platforms and named pipes on
/// Windows.  This type lets callers choose an endpoint without making the
/// connection and discovery APIs platform-specific.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Endpoint {
    /// A Unix domain socket path.
    #[cfg(unix)]
    UnixSocket(PathBuf),

    /// A Windows named-pipe path.
    #[cfg(windows)]
    NamedPipe(PathBuf),
}

impl Endpoint {
    /// The endpoint kind native to this platform at `path`.
    pub fn from_path(path: impl Into<PathBuf>) -> Self {
        #[cfg(unix)]
        return Self::UnixSocket(path.into());
        #[cfg(windows)]
        return Self::NamedPipe(path.into());
    }

    pub fn path(&self) -> &Path {
        match self {
            #[cfg(unix)]
            Self::UnixSocket(path) => path,
            #[cfg(windows)]
            Self::NamedPipe(path) => path,
        }
    }
}

#[derive(Error)]
pub(crate) enum TaskError {
    #[error("I/O error while communicating with Watchman")]
    Io(#[from] std::io::Error),

    #[error("Task is shutting down")]
    Shutdown,

    #[error("EOF on Watchman socket")]
    Eof,

    #[error("Failed to deserialize a Watchman response")]
    Deserialize {
        #[source]
        source: anyhow::Error,
        data: Vec<u8>,
    },

    #[error("Watchman response frame exceeds the maximum size")]
    FrameTooLarge,
}

impl std::fmt::Debug for TaskError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => formatter
                .debug_struct("Io")
                .field("kind", &error.kind())
                .finish(),
            Self::Shutdown => formatter.write_str("Shutdown"),
            Self::Eof => formatter.write_str("Eof"),
            Self::Deserialize { .. } => formatter.write_str("Deserialize"),
            Self::FrameTooLarge => formatter.write_str("FrameTooLarge"),
        }
    }
}

#[derive(Clone, Default)]
pub struct Connector {
    watchman_cli_path: Option<PathBuf>,
    endpoint: Option<Endpoint>,
    watchman_sock: Option<Endpoint>,
}

impl Connector {
    pub fn new() -> Self {
        Self {
            // Keep this eager read for compatibility with the existing
            // builder: the environment at construction time is the one a
            // Connector observes.  It remains distinct from an explicitly
            // configured endpoint so a later builder call can override it.
            watchman_sock: std::env::var_os("WATCHMAN_SOCK").map(Endpoint::from_path),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn watchman_cli_path<P: AsRef<Path>>(mut self, path: P) -> Self {
        self.watchman_cli_path = Some(path.as_ref().to_path_buf());
        self
    }

    /// Use this endpoint instead of environment or command-line discovery.
    #[must_use]
    pub fn endpoint(mut self, endpoint: Endpoint) -> Self {
        self.endpoint = Some(endpoint);
        self
    }

    #[cfg(unix)]
    #[must_use]
    pub fn unix_domain_socket<P: AsRef<Path>>(self, path: P) -> Self {
        self.endpoint(Endpoint::UnixSocket(path.as_ref().to_path_buf()))
    }

    #[cfg(windows)]
    #[must_use]
    pub fn named_pipe_path<P: AsRef<Path>>(self, path: P) -> Self {
        self.endpoint(Endpoint::NamedPipe(path.as_ref().to_path_buf()))
    }

    /// Resolve the endpoint used to connect to Watchman.
    ///
    /// Resolution prefers a configured endpoint, then the `WATCHMAN_SOCK`
    /// value captured by [`Connector::new`], an explicitly configured
    /// Watchman executable, and finally `watchman` found through `PATH`.
    pub async fn resolve_endpoint(&self) -> Result<Endpoint, Error> {
        if let Some(endpoint) = self.endpoint.as_ref().or(self.watchman_sock.as_ref()) {
            return Ok(endpoint.clone());
        }

        let watchman_path = self
            .watchman_cli_path
            .as_deref()
            .unwrap_or_else(|| Path::new("watchman"));

        let mut cmd = Command::new(watchman_path);
        cmd.args(["--output-encoding", "bser-v2", "get-sockname"]);

        #[cfg(windows)]
        cmd.creation_flags(winapi::um::winbase::CREATE_NO_WINDOW);

        let output = cmd
            .output()
            .await
            .map_err(|source| Error::ConnectionDiscovery {
                watchman_path: watchman_path.to_path_buf(),
                reason: format!("could not start Watchman CLI ({})", source.kind()),
                status: None,
                stderr: String::new(),
            })?;

        if !output.status.success() {
            return Err(Error::ConnectionDiscovery {
                watchman_path: watchman_path.to_path_buf(),
                reason: "watchman get-sockname exited unsuccessfully".to_string(),
                status: Some(output.status),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            });
        }

        let info =
            parse_discovery_response(&output.stdout).ok_or_else(|| Error::ConnectionDiscovery {
                watchman_path: watchman_path.to_path_buf(),
                reason: "watchman get-sockname emitted invalid protocol output".to_string(),
                status: Some(output.status),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            })?;

        if let Some(message) = info.error {
            return Err(Error::WatchmanServerError {
                message,
                command: "get-sockname".into(),
            });
        }

        match info.unix_domain.as_ref().or(info.sockname.as_ref()) {
            Some(path) => Ok(Endpoint::from_path(path)),
            None => Err(Error::MissingField {
                fieldname: "sockname",
                command: "get-sockname".into(),
                response: format!("{info:#?}"),
            }),
        }
    }

    pub async fn connect(&self) -> Result<Client, Error> {
        let endpoint = self.resolve_endpoint().await?;
        let stream = transport::connect(endpoint).await?;
        let (client, mut task) = Client::with_stream(stream);
        tokio::spawn(async move {
            // `ClientTask::run` delivers terminal failures to pending callers.
            // Library code must not write to a process-owned stderr stream.
            let _result = task.run().await;
        });

        Ok(client)
    }
}

/// Discovery commands write a single BSER response to stdout. Treat all other
/// stdout bytes as a protocol violation: accepting a valid frame surrounded by
/// diagnostics would make endpoint discovery depend on incidental CLI output.
fn parse_discovery_response(stdout: &[u8]) -> Option<GetSockNameResponse> {
    let mut remaining = BytesMut::from(stdout);
    let mut splitter = BserSplitter;
    let frame = splitter.decode(&mut remaining).ok()??;

    if !remaining.is_empty() {
        return None;
    }

    serde_bser::from_slice(&frame).ok()
}

#[derive(Debug, Clone)]
pub struct CanonicalPath(PathBuf);

impl CanonicalPath {
    pub fn canonicalize<P: AsRef<Path>>(path: P) -> Result<Self, std::io::Error> {
        let path = std::fs::canonicalize(path)?;
        Ok(Self(Self::strip_unc_escape(path)))
    }

    pub fn with_canonicalized_path(path: PathBuf) -> Self {
        assert!(
            path.is_absolute(),
            "attempted to call \
             CanonicalPath::with_canonicalized_path on a non-canonical path! \
             You probably want to call CanonicalPath::canonicalize instead!"
        );
        Self(Self::strip_unc_escape(path))
    }

    #[cfg(windows)]
    #[inline]
    fn strip_unc_escape(path: PathBuf) -> PathBuf {
        match path.to_str() {
            Some(s) if s.starts_with("\\\\?\\") => PathBuf::from(&s[4..]),
            _ => path,
        }
    }

    #[cfg(unix)]
    #[inline]
    fn strip_unc_escape(path: PathBuf) -> PathBuf {
        path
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

struct SendRequest {
    buf: Vec<u8>,
    tx: tokio::sync::oneshot::Sender<Result<Bytes, String>>,
}

impl SendRequest {
    fn respond(self, result: Result<Bytes, String>) {
        // The receiver is gone when the caller dropped its request future.
        let _ = self.tx.send(result);
    }
}

enum SubscriptionNotification {
    Pdu(Bytes),
    Canceled,
}

struct SubscriptionChannel {
    tx: Sender<SubscriptionNotification>,
    terminal: tokio::sync::mpsc::OwnedPermit<SubscriptionNotification>,
}

enum TaskItem {
    QueueRequest(SendRequest),
    RegisterSubscription(String, Sender<SubscriptionNotification>),
    RemoveSubscription(String),
}

pub(crate) struct BserSplitter;

impl Decoder for BserSplitter {
    type Item = Bytes;
    type Error = TaskError;

    fn decode(&mut self, buf: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        let Some(total_size) = parse_frame_length(buf.as_ref())? else {
            return Ok(None);
        };

        if buf.len() < total_size {
            buf.reserve(total_size - buf.len());
            return Ok(None);
        }

        let ret = buf.split_to(total_size);
        Ok(Some(ret.freeze()))
    }
}

fn parse_frame_length(buf: &[u8]) -> Result<Option<usize>, TaskError> {
    serde_bser::frame::parse_frame_length(buf).map_err(|error| match error {
        serde_bser::frame::FrameError::LengthOverflow
        | serde_bser::frame::FrameError::FrameTooLarge { .. } => TaskError::FrameTooLarge,
        error => TaskError::Deserialize {
            source: error.into(),
            data: bounded_error_data(buf),
        },
    })
}

fn bounded_error_data(buf: &[u8]) -> Vec<u8> {
    const MAX_ERROR_BYTES: usize = 4096;
    buf[..buf.len().min(MAX_ERROR_BYTES)].to_vec()
}

#[derive(Clone)]
pub struct Client {
    request_tx: Sender<TaskItem>,
}

/// Owns the connection. Requests are written one at a time and each response
/// completes the oldest queued request, so callers may issue requests
/// concurrently; unilateral subscription PDUs are routed by name.
struct ClientTask {
    writer: tokio::io::WriteHalf<Box<dyn ReadWriteStream>>,
    reader: FramedRead<tokio::io::ReadHalf<Box<dyn ReadWriteStream>>, BserSplitter>,
    request_rx: Receiver<TaskItem>,
    request_queue: VecDeque<SendRequest>,
    waiting_response: bool,
    subscriptions: HashMap<String, SubscriptionChannel>,
}

impl Drop for ClientTask {
    fn drop(&mut self) {
        self.fail_all(&TaskError::Shutdown);
    }
}

impl ClientTask {
    fn new(stream: Box<dyn ReadWriteStream>, request_rx: Receiver<TaskItem>) -> Self {
        let (reader, writer) = tokio::io::split(stream);
        Self {
            writer,
            reader: FramedRead::new(reader, BserSplitter),
            request_rx,
            request_queue: VecDeque::new(),
            waiting_response: false,
            subscriptions: HashMap::new(),
        }
    }

    async fn run(&mut self) -> Result<(), TaskError> {
        match self.run_loop().await {
            Err(err) => {
                self.fail_all(&err);
                Err(err)
            }
            ok => ok,
        }
    }

    async fn run_loop(&mut self) -> Result<(), TaskError> {
        loop {
            futures::select_biased! {
                pdu = self.reader.next().fuse() => {
                    match pdu {
                        Some(pdu) => self.process_pdu(pdu?).await?,
                        None if !self.waiting_response && self.request_queue.is_empty() => {
                            return Ok(())
                        }
                        None => return Err(TaskError::Eof),
                    }
                }
                task = self.request_rx.recv().fuse() => {
                    match task {
                        Some(TaskItem::QueueRequest(request)) => self.queue_request(request).await?,
                        Some(TaskItem::RegisterSubscription(name, tx)) => {
                            self.register_subscription(name, tx).await;
                        }
                        Some(TaskItem::RemoveSubscription(name)) => {
                            self.subscriptions.remove(&name);
                        }
                        None => {
                            if let Err(err) = self.writer.shutdown().await {
                                if !matches!(
                                    err.kind(),
                                    std::io::ErrorKind::NotConnected
                                        | std::io::ErrorKind::BrokenPipe
                                        | std::io::ErrorKind::ConnectionReset
                                ) {
                                    return Err(err.into());
                                }
                            }
                            break;
                        }
                    }
                }
            }
        }

        Ok(())
    }

    async fn register_subscription(&mut self, name: String, tx: Sender<SubscriptionNotification>) {
        // Reserving fails only when the subscriber already dropped its receiver.
        let Ok(terminal) = tx.clone().reserve_owned().await else {
            return;
        };
        self.subscriptions
            .insert(name, SubscriptionChannel { tx, terminal });
    }

    fn fail_all(&mut self, err: &TaskError) {
        while let Some(request) = self.request_queue.pop_front() {
            request.respond(Err(err.to_string()));
        }
        for (_, subscription) in self.subscriptions.drain() {
            subscription
                .terminal
                .send(SubscriptionNotification::Canceled);
        }
    }

    async fn send_next_request(&mut self) -> Result<(), TaskError> {
        if self.waiting_response {
            return Ok(());
        }
        if let Some(request) = self.request_queue.front() {
            self.writer.write_all(&request.buf).await?;
            self.waiting_response = true;
        }
        Ok(())
    }

    async fn queue_request(&mut self, request: SendRequest) -> Result<(), TaskError> {
        self.request_queue.push_back(request);
        self.send_next_request().await?;
        Ok(())
    }

    async fn process_pdu(&mut self, pdu: Bytes) -> Result<(), TaskError> {
        use serde::Deserialize;
        #[derive(Deserialize, Debug)]
        #[expect(
            clippy::struct_field_names,
            reason = "mirrors the wire field that marks a unilateral PDU"
        )]
        pub struct Unilateral {
            #[expect(unused)]
            pub unilateral: bool,
            pub subscription: String,
            #[serde(default)]
            pub canceled: bool,
        }

        // Anything that is not a subscription PDU answers the oldest request.
        // Parsed directly rather than through `bunser`, which would copy every
        // non-matching response into an error.
        // A subscription PDU for an unregistered name belongs to a subscription
        // that was already canceled or removed, and is dropped.
        if let Ok(unilateral) = serde_bser::from_slice::<Unilateral>(&pdu) {
            if unilateral.canceled {
                if let Some(subscription) = self.subscriptions.remove(&unilateral.subscription) {
                    subscription
                        .terminal
                        .send(SubscriptionNotification::Canceled);
                }
            } else if let Some(subscription) = self.subscriptions.get_mut(&unilateral.subscription)
            {
                match subscription.tx.try_send(SubscriptionNotification::Pdu(pdu)) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) => {
                        if let Some(subscription) =
                            self.subscriptions.remove(&unilateral.subscription)
                        {
                            subscription
                                .terminal
                                .send(SubscriptionNotification::Canceled);
                        }
                    }
                    Err(TrySendError::Closed(_)) => {
                        self.subscriptions.remove(&unilateral.subscription);
                    }
                }
            }
        } else if let Some(request) = self
            .waiting_response
            .then(|| self.request_queue.pop_front())
            .flatten()
        {
            self.waiting_response = false;
            request.respond(Ok(pdu));
        } else {
            return Ok(());
        }

        self.send_next_request().await?;
        Ok(())
    }
}

pub(crate) fn bunser<T>(buf: &[u8]) -> Result<T, Error>
where
    T: serde::de::DeserializeOwned,
{
    let response: T = serde_bser::from_slice(buf).map_err(|source| Error::Deserialize {
        source: source.into(),
        data: buf.to_vec(),
    })?;
    Ok(response)
}

impl Client {
    fn with_stream(stream: Box<dyn ReadWriteStream>) -> (Self, ClientTask) {
        let (request_tx, request_rx) = tokio::sync::mpsc::channel(128);
        (Self { request_tx }, ClientTask::new(stream, request_rx))
    }
}

async fn send_request<Request, Response>(
    request_tx: &Sender<TaskItem>,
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
    serde_bser::ser::serialize(&mut buf, &request).map_err(|source| Error::Serialize {
        source: source.into(),
    })?;

    let (tx, rx) = tokio::sync::oneshot::channel();
    request_tx
        .send(TaskItem::QueueRequest(SendRequest { buf, tx }))
        .await
        .map_err(|_| ConnectionLost::ClientTaskExited)?;

    let pdu_data = rx
        .await
        .map_err(|_| ConnectionLost::ClientTaskExited)?
        .map_err(ConnectionLost::Error)?;

    // Callers asking for a raw `Value` receive error responses as data.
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

#[expect(clippy::large_enum_variant)]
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
    request_tx: Sender<TaskItem>,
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
        let _: UnsubscribeResponse = send_request(
            &self.request_tx,
            Unsubscribe("unsubscribe", self.root.root, self.name),
        )
        .await?;
        Ok(())
    }
}

impl Client {
    #[doc(hidden)]
    pub async fn generic_request<Request, Response>(
        &self,
        request: Request,
    ) -> Result<Response, Error>
    where
        Request: serde::Serialize + std::fmt::Debug,
        Response: serde::de::DeserializeOwned + 'static,
    {
        send_request(&self.request_tx, request).await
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
            request_tx: self.request_tx.clone(),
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
    use std::io;

    use futures::stream;
    use futures::stream::TryStreamExt;
    use tokio::io::AsyncReadExt;
    use tokio::io::duplex;
    use tokio_util::io::StreamReader;

    use super::*;

    fn test_root() -> ResolvedRoot {
        ResolvedRoot {
            root: PathBuf::from("/root"),
            relative: None,
            watcher: "test".to_owned(),
        }
    }

    fn test_subscription(
        name: &str,
        request_tx: Sender<TaskItem>,
        responses: Receiver<SubscriptionNotification>,
        canceled: bool,
    ) -> Subscription<NameOnly> {
        Subscription {
            name: name.to_owned(),
            request_tx,
            root: test_root(),
            responses,
            canceled,
            _phantom: PhantomData,
        }
    }

    fn boxed(stream: tokio::io::DuplexStream) -> Box<dyn ReadWriteStream> {
        Box::new(stream)
    }

    fn bser(value: serde_json::Value) -> Vec<u8> {
        serde_bser::ser::serialize(Vec::new(), value).expect("serialize BSER")
    }

    fn files_changed_pdu(subscription: &str) -> Vec<u8> {
        bser(serde_json::json!({
            "version": "0.1.0",
            "subscription": subscription,
            "unilateral": true,
            "clock": "c:1:1",
            "files": [],
        }))
    }

    async fn queue_request(
        task: &mut ClientTask,
        command: &str,
    ) -> tokio::sync::oneshot::Receiver<Result<Bytes, String>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut buf = vec![];
        serde_bser::ser::serialize(&mut buf, [command]).expect("serialize request");
        task.queue_request(SendRequest { buf, tx })
            .await
            .expect("queue request");
        rx
    }

    #[tokio::test]
    async fn framed_reader_yields_each_frame_for_any_chunking() {
        async fn read_bser(buf: &[u8], chunk_size: usize) -> Vec<Bytes> {
            let chunks = buf
                .chunks(chunk_size)
                .map(|c| Result::<_, io::Error>::Ok(Bytes::copy_from_slice(c)));

            let reader = StreamReader::new(stream::iter(chunks));

            FramedRead::new(reader, BserSplitter)
                .map_err(TaskError::from)
                .try_collect()
                .await
                .unwrap()
        }

        let frames = [
            Bytes::from_static(
                b"\x00\x02\x00\x00\x00\x00\x03\x0d\x01\x03\x01\x02\x03\x05value\x03\x01",
            ),
            Bytes::from_static(
                b"\x00\x02\x00\x00\x00\x00\x03\x0d\x01\x03\x01\x02\x03\x05value\x03\x02",
            ),
            Bytes::from_static(
                b"\x00\x02\x00\x00\x00\x00\x03\x0d\x01\x03\x01\x02\x03\x05value\x03\x03",
            ),
        ];

        let mut buf = vec![];
        for frame in &frames {
            buf.extend_from_slice(frame);
        }

        assert_eq!(frames, read_bser(&buf, 1).await.as_slice());
        assert_eq!(frames, read_bser(&buf, 2).await.as_slice());
        assert_eq!(frames, read_bser(&buf, 10).await.as_slice());
        assert_eq!(frames, read_bser(&buf, buf.len()).await.as_slice());
    }

    #[test]
    fn decoder_accepts_every_split_position() {
        let frames = [
            Bytes::from_static(
                b"\x00\x02\x00\x00\x00\x00\x03\x0d\x01\x03\x01\x02\x03\x05value\x03*",
            ),
            Bytes::from_static(b"\x00\x01\x05\x0d\x00\x00\x00\x01\x03\x01\x02\x03\x05value\x03*"),
        ];
        for frame in frames {
            for split in 0..=frame.len() {
                let mut bytes = BytesMut::from(&frame[..split]);
                let first = BserSplitter.decode(&mut bytes).unwrap();
                if split < frame.len() {
                    assert!(first.is_none(), "split {split} produced a partial frame");
                    bytes.extend_from_slice(&frame[split..]);
                    assert_eq!(
                        BserSplitter.decode(&mut bytes).unwrap(),
                        Some(frame.clone())
                    );
                } else {
                    assert_eq!(first, Some(frame.clone()));
                }
                assert!(bytes.is_empty());
            }
        }
    }

    #[test]
    fn decoder_splits_coalesced_frames_without_aggregate_limit() {
        let payload_len = serde_bser::frame::MAX_FRAME_BYTES / 2 + 100;
        let mut input = BytesMut::new();
        for _ in 0..2 {
            let string_len = payload_len - 12;
            let mut frame = vec![0, 2, 0, 0, 0, 0, 0x05];
            frame.extend_from_slice(&i32::try_from(payload_len).unwrap().to_le_bytes());
            frame.extend_from_slice(&[0, 0x05]);
            frame.extend_from_slice(&1_i32.to_le_bytes());
            frame.extend_from_slice(&[0x02, 0x05]);
            frame.extend_from_slice(&i32::try_from(string_len).unwrap().to_le_bytes());
            frame.resize(frame.len() + string_len, 0);
            input.extend_from_slice(&frame);
        }

        let first = BserSplitter
            .decode(&mut input)
            .unwrap()
            .expect("first frame");
        assert_eq!(first.len(), payload_len + 11);
        let second = BserSplitter
            .decode(&mut input)
            .unwrap()
            .expect("second frame");
        assert_eq!(second.len(), payload_len + 11);
        assert!(input.is_empty());
    }

    #[test]
    fn decoder_rejects_invalid_header() {
        let mut bytes = BytesMut::from([0; 10].as_slice());
        assert!(matches!(
            BserSplitter.decode(&mut bytes),
            Err(TaskError::Deserialize { .. })
        ));
    }

    #[test]
    fn decoder_rejects_oversized_frames() {
        let mut bytes = BytesMut::from(
            [
                0, 2, 0, 0, 0, 0, 0x06, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f,
            ]
            .as_slice(),
        );
        assert!(matches!(
            BserSplitter.decode(&mut bytes),
            Err(TaskError::FrameTooLarge)
        ));
    }

    #[tokio::test]
    async fn cancel_after_server_cancellation_does_not_send_unsubscribe() {
        let (request_tx, mut request_rx) = tokio::sync::mpsc::channel(1);
        let (_notification_tx, notification_rx) = tokio::sync::mpsc::channel(1);
        let subscription = test_subscription("already-canceled", request_tx, notification_rx, true);
        subscription
            .cancel()
            .await
            .expect("cancellation is idempotent");
        assert!(request_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn subscription_overflow_cancels_after_accepted_notifications_drain() {
        let (stream, _peer) = duplex(64);
        let (request_tx, request_rx) = tokio::sync::mpsc::channel(1);
        let mut task = ClientTask::new(boxed(stream), request_rx);

        let (notification_tx, notification_rx) =
            tokio::sync::mpsc::channel(SUBSCRIPTION_CHANNEL_CAPACITY);
        task.register_subscription("sub".to_owned(), notification_tx)
            .await;
        let mut subscription = test_subscription("sub", request_tx, notification_rx, false);

        let pdu = files_changed_pdu("sub");
        for _ in 0..=MAX_PENDING_SUBSCRIPTION_DATA {
            task.process_pdu(Bytes::from(pdu.clone()))
                .await
                .expect("process subscription notification");
        }
        assert!(task.subscriptions.is_empty());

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

    #[test]
    fn test_bounds() {
        fn assert_bounds<T: std::error::Error + Sync + Send + 'static>() {}
        assert_bounds::<Error>();
        assert_bounds::<TaskError>();
    }

    #[tokio::test]
    async fn client_task_exits_cleanly_when_all_client_handles_drop() {
        let (stream, _peer) = duplex(64);
        let (request_tx, request_rx) = tokio::sync::mpsc::channel(1);
        let mut task = ClientTask::new(boxed(stream), request_rx);

        drop(request_tx);

        task.run()
            .await
            .expect("dropping every client handle should shut the task down cleanly");
    }

    #[tokio::test]
    async fn client_task_exits_cleanly_when_idle_server_closes_connection() {
        let (stream, peer) = duplex(64);
        let (_request_tx, request_rx) = tokio::sync::mpsc::channel(1);
        let mut task = ClientTask::new(boxed(stream), request_rx);

        drop(peer);

        task.run()
            .await
            .expect("idle EOF after the server closes a completed connection should be clean");
    }

    #[tokio::test]
    async fn terminal_failure_errors_queued_requests_and_cancels_subscriptions() {
        let (stream, peer) = duplex(64);
        let (_request_tx, request_rx) = tokio::sync::mpsc::channel(1);
        let mut task = ClientTask::new(boxed(stream), request_rx);

        let (notification_tx, mut notification_rx) =
            tokio::sync::mpsc::channel(SUBSCRIPTION_CHANNEL_CAPACITY);
        task.register_subscription("sub".to_owned(), notification_tx)
            .await;

        let response_rx = queue_request(&mut task, "version").await;
        assert!(task.waiting_response);

        drop(peer);

        let result = task.run().await;
        assert!(matches!(result, Err(TaskError::Eof)));
        assert!(task.request_queue.is_empty());
        assert!(task.subscriptions.is_empty());
        assert!(response_rx.await.expect("response delivered").is_err());
        assert!(matches!(
            notification_rx
                .recv()
                .await
                .expect("terminal notification delivered"),
            SubscriptionNotification::Canceled
        ));
    }

    #[tokio::test]
    async fn fifo_request_routing_with_interleaved_unilateral_notifications() {
        let (stream, mut peer) = duplex(64);
        let (_request_tx, request_rx) = tokio::sync::mpsc::channel(1);
        let mut task = ClientTask::new(boxed(stream), request_rx);

        let (notification_tx, mut notification_rx) =
            tokio::sync::mpsc::channel(SUBSCRIPTION_CHANNEL_CAPACITY);
        task.register_subscription("sub".to_owned(), notification_tx)
            .await;

        let version_rx = queue_request(&mut task, "version").await;
        let roots_rx = queue_request(&mut task, "watch-list").await;
        assert_eq!(task.request_queue.len(), 2);

        let run_task = tokio::spawn(async move { task.run().await });

        let unilateral = files_changed_pdu("sub");
        let version_response = bser(serde_json::json!({"version": "1.2.3"}));
        let roots_response = bser(serde_json::json!({"roots": []}));

        peer.write_all(&unilateral).await.expect("write unilateral");
        peer.write_all(&version_response)
            .await
            .expect("write version response");
        peer.write_all(&roots_response)
            .await
            .expect("write watch-list response");

        match notification_rx.recv().await.expect("unilateral delivered") {
            SubscriptionNotification::Pdu(pdu) => assert_eq!(pdu, unilateral),
            SubscriptionNotification::Canceled => panic!("expected unilateral PDU"),
        }

        let version_data = version_rx
            .await
            .expect("version response delivered")
            .expect("version request succeeded");
        assert_eq!(version_data, version_response);

        let roots_data = roots_rx
            .await
            .expect("watch-list response delivered")
            .expect("watch-list request succeeded");
        assert_eq!(roots_data, roots_response);

        drop(peer);
        run_task
            .await
            .expect("task joined")
            .expect("clean shutdown after responses");
    }

    #[tokio::test]
    async fn concurrent_requests_receive_their_own_responses() {
        let (stream, mut server) = duplex(4096);
        let (client, mut task) = Client::with_stream(boxed(stream));
        tokio::spawn(async move { task.run().await });

        let server = async {
            let mut buf = vec![0; 4096];
            // The client writes the second request only after the first
            // response arrives, so each read yields exactly one request.
            for _ in 0..2 {
                let len = server.read(&mut buf).await.expect("read request");
                let request: serde_json::Value =
                    serde_bser::from_slice(&buf[..len]).expect("decode request");
                let response = match request[0].as_str() {
                    Some("version") => serde_json::json!({"version": "1.2.3"}),
                    Some("watch-list") => serde_json::json!({"roots": ["/a", "/b"]}),
                    other => panic!("unexpected request {other:?}"),
                };
                server.write_all(&bser(response)).await.expect("respond");
            }
        };
        let (version, roots, ()) = tokio::join!(client.version(), client.watch_list(), server);

        assert_eq!(version.expect("version").version, "1.2.3");
        assert_eq!(roots.expect("watch-list").roots.len(), 2);
    }

    #[tokio::test]
    async fn failed_subscribe_removes_subscription_routing_state() {
        let (stream, mut server) = duplex(4096);
        let (client, mut task) = Client::with_stream(boxed(stream));
        let task = tokio::spawn(async move {
            let result = task.run().await;
            (result, task)
        });

        let server = async {
            let mut buf = vec![0; 4096];
            assert!(server.read(&mut buf).await.expect("read request") > 0);
            let error = bser(serde_json::json!({"version": "1", "error": "no such root"}));
            server.write_all(&error).await.expect("respond");
        };
        let root = test_root();
        let (result, ()) = tokio::join!(
            client.subscribe::<NameOnly>(&root, SubscribeRequest::default()),
            server
        );
        assert!(matches!(result, Err(Error::WatchmanServerError { .. })));

        drop(client);
        let (run_result, task) = task.await.expect("task joined");
        run_result.expect("clean shutdown");
        assert!(task.subscriptions.is_empty());
    }
}
