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
#![cfg_attr(fbcode_build, deny(warnings))]

use std::collections::HashMap;
use std::collections::VecDeque;
use std::marker::PhantomData;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::sync::Arc;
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
use tokio::sync::Mutex;
use tokio::sync::mpsc::Receiver;
use tokio::sync::mpsc::Sender;
use tokio::sync::mpsc::error::TrySendError;
use tokio_util::codec::Decoder;
use tokio_util::codec::FramedRead;

use crate::COMMAND_SHUTDOWN_SERVER;
use crate::fields::NameOnly;
use crate::fields::QueryFieldList;
use crate::pdu::*;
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
    #[error("The Watchman server reported an error")]
    WatchmanResponseError { message: String },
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

    #[error("Seriaization error")]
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
            Self::WatchmanResponseError { .. } => formatter.write_str("WatchmanResponseError"),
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
            watchman_sock: std::env::var_os("WATCHMAN_SOCK").map(endpoint_from_path),
            ..Self::default()
        }
    }

    pub fn watchman_cli_path<P: AsRef<Path>>(mut self, path: P) -> Self {
        self.watchman_cli_path = Some(path.as_ref().to_path_buf());
        self
    }

    /// Use this endpoint instead of environment or command-line discovery.
    pub fn endpoint(mut self, endpoint: Endpoint) -> Self {
        self.endpoint = Some(endpoint);
        self
    }

    /// Use a Unix domain socket instead of environment or command-line
    /// discovery.
    #[cfg(unix)]
    pub fn unix_domain_socket<P: AsRef<Path>>(self, path: P) -> Self {
        self.endpoint(Endpoint::UnixSocket(path.as_ref().to_path_buf()))
    }

    /// Use a Windows named pipe instead of environment or command-line
    /// discovery.
    #[cfg(windows)]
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
                stderr: "".to_string(),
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

        let debug = format!("{:#?}", info);

        if let Some(message) = info.error {
            return Err(Error::WatchmanServerError {
                message,
                command: "get-sockname".into(),
            });
        }

        info.unix_domain
            .or(info.sockname)
            .map(endpoint_from_path)
            .ok_or_else(|| Error::MissingField {
                fieldname: "sockname",
                command: "get-sockname".into(),
                response: debug,
            })
    }

    /// Resolve a Unix domain socket path.
    ///
    /// This compatibility helper remains available for one client release.
    /// New code should use [`Connector::resolve_endpoint`].
    #[cfg(unix)]
    #[deprecated(
        since = "0.1.0",
        note = "use `Connector::resolve_endpoint` to support platform-native Watchman endpoints"
    )]
    pub async fn resolve_unix_domain_path(&self) -> Result<PathBuf, Error> {
        match self.resolve_endpoint().await? {
            Endpoint::UnixSocket(path) => Ok(path),
        }
    }

    pub async fn connect(&self) -> Result<Client, Error> {
        let endpoint = self.resolve_endpoint().await?;
        let stream = transport::connect(endpoint).await?;

        let (reader, writer) = tokio::io::split(stream);

        let (request_tx, request_rx) = tokio::sync::mpsc::channel(128);

        let mut task = ClientTask {
            writer,
            reader: FramedRead::new(reader, BserSplitter),
            request_rx,
            request_queue: VecDeque::new(),
            waiting_response: false,
            expecting_disconnect: false,
            subscriptions: HashMap::new(),
        };
        tokio::spawn(async move {
            // `ClientTask::run` delivers terminal failures to pending callers.
            // Library code must not write to a process-owned stderr stream.
            let _result = task.run().await;
        });

        let inner = Arc::new(Mutex::new(ClientInner { request_tx }));

        Ok(Client { inner })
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

#[cfg(unix)]
fn endpoint_from_path(path: impl Into<PathBuf>) -> Endpoint {
    Endpoint::UnixSocket(path.into())
}

#[cfg(windows)]
fn endpoint_from_path(path: impl Into<PathBuf>) -> Endpoint {
    Endpoint::NamedPipe(path.into())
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
    expects_disconnect: bool,
    tx: tokio::sync::oneshot::Sender<Result<Bytes, String>>,
}

impl SendRequest {
    fn respond(self, result: Result<Bytes, String>) {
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
    inner: Arc<Mutex<ClientInner>>,
}

struct ClientTask {
    writer: tokio::io::WriteHalf<Box<dyn ReadWriteStream>>,
    reader: FramedRead<tokio::io::ReadHalf<Box<dyn ReadWriteStream>>, BserSplitter>,
    request_rx: Receiver<TaskItem>,
    request_queue: VecDeque<SendRequest>,
    waiting_response: bool,
    expecting_disconnect: bool,
    subscriptions: HashMap<String, SubscriptionChannel>,
}

impl Drop for ClientTask {
    fn drop(&mut self) {
        self.fail_all(&TaskError::Shutdown)
    }
}

impl ClientTask {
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
                            self.register_subscription(name, tx).await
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
        if !self.waiting_response && !self.request_queue.is_empty() {
            match self
                .writer
                .write_all(&self.request_queue.front().expect("not empty").buf)
                .await
            {
                Err(err) => {
                    return Err(err.into());
                }
                Ok(_) => self.waiting_response = true,
            }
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
        pub struct Unilateral {
            #[allow(unused)]
            pub unilateral: bool,
            pub subscription: String,
            #[serde(default)]
            pub canceled: bool,
        }

        if let Ok(unilateral) = bunser::<Unilateral>(&pdu) {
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
                        let subscription = self
                            .subscriptions
                            .remove(&unilateral.subscription)
                            .expect("subscription remains registered");
                        subscription
                            .terminal
                            .send(SubscriptionNotification::Canceled);
                    }
                    Err(TrySendError::Closed(_)) => {
                        self.subscriptions.remove(&unilateral.subscription);
                    }
                }
            }
        } else if self.waiting_response {
            let request = self
                .request_queue
                .pop_front()
                .expect("waiting_response is only true when request_queue is not empty");
            self.waiting_response = false;
            self.expecting_disconnect = request.expects_disconnect;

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

struct ClientInner {
    request_tx: Sender<TaskItem>,
}

impl ClientInner {
    pub(crate) async fn generic_request<Request, Response>(
        &mut self,
        request: Request,
    ) -> Result<Response, Error>
    where
        Request: serde::Serialize + std::fmt::Debug,
        Response: serde::de::DeserializeOwned + 'static,
    {
        let mut request_data = vec![];
        serde_bser::ser::serialize(&mut request_data, &request).map_err(|source| {
            Error::Serialize {
                source: source.into(),
            }
        })?;
        let expects_disconnect = request_expects_disconnect(&request_data);

        let (tx, rx) = tokio::sync::oneshot::channel();
        self.request_tx
            .send(TaskItem::QueueRequest(SendRequest {
                buf: request_data,
                expects_disconnect,
                tx,
            }))
            .await
            .map_err(|_| ConnectionLost::ClientTaskExited)?;

        let pdu_data = rx
            .await
            .map_err(|_| ConnectionLost::ClientTaskExited)?
            .map_err(ConnectionLost::Error)?;

        use serde::Deserialize;
        #[derive(Deserialize, Debug)]
        struct MaybeError {
            #[serde(default)]
            error: Option<String>,
        }

        if std::any::TypeId::of::<Response>() != std::any::TypeId::of::<Value>() {
            let maybe_err: MaybeError = bunser(&pdu_data)?;
            if let Some(message) = maybe_err.error {
                return Err(Error::WatchmanServerError {
                    message,
                    command: format!("{:#?}", request),
                });
            }
        }

        let response: Response = bunser(&pdu_data)?;
        Ok(response)
    }
}

#[allow(clippy::large_enum_variant)]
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
    inner: Arc<Mutex<ClientInner>>,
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

    #[allow(clippy::should_implement_trait)]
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
        let mut inner = self.inner.lock().await;
        let _: UnsubscribeResponse = inner
            .generic_request(Unsubscribe("unsubscribe", self.root.root, self.name))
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
        let mut inner = self.inner.lock().await;
        let response: Response = inner.generic_request(request).await?;
        Ok(response)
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
        let request = StateEnterLeaveRequest(
            "state-enter",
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

    pub async fn state_leave(
        &self,
        root: &ResolvedRoot,
        state_name: &str,
        sync_timeout: SyncTimeout,
        metadata: Option<Value>,
    ) -> Result<(), Error> {
        let request = StateEnterLeaveRequest(
            "state-leave",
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

        let response: QueryResult<F> = self.generic_request(query.clone()).await?;

        Ok(response)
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

        {
            let inner = self.inner.lock().await;
            inner
                .request_tx
                .send(TaskItem::RegisterSubscription(name.clone(), tx))
                .await
                .map_err(|_| ConnectionLost::ClientTaskExited)?;
        }

        let subscription = Subscription::<F> {
            name,
            inner: Arc::clone(&self.inner),
            root: root.clone(),
            responses,
            canceled: false,
            _phantom: PhantomData,
        };

        let response: SubscribeResponse = match self.generic_request(query).await {
            Ok(response) => response,
            Err(error) => {
                let inner = self.inner.lock().await;
                let _ignored = inner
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
                    relative_root: root.relative.clone(),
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
        let response: TriggerResponse = self
            .generic_request(TriggerCommand("trigger", root.root.clone(), request))
            .await?;
        Ok(response)
    }

    pub async fn remove_trigger(
        &self,
        root: &ResolvedRoot,
        name: &str,
    ) -> Result<TriggerDelResponse, Error> {
        let response: TriggerDelResponse = self
            .generic_request(TriggerDelCommand(
                "trigger-del",
                root.root.clone(),
                name.into(),
            ))
            .await?;
        Ok(response)
    }

    pub async fn list_triggers(&self, root: &ResolvedRoot) -> Result<TriggerListResponse, Error> {
        let response: TriggerListResponse = self
            .generic_request(TriggerListCommand("trigger-list", root.root.clone()))
            .await?;
        Ok(response)
    }

    pub async fn get_asserted_states(
        &self,
        root: &ResolvedRoot,
    ) -> Result<GetAssertedStatesResponse, Error> {
        let request = GetAssertedStatesRequest("debug-get-asserted-states", root.root.clone());

        let response: GetAssertedStatesResponse = self.generic_request(request).await?;
        Ok(response)
    }
}

fn request_expects_disconnect(request_data: &[u8]) -> bool {
    match serde_bser::from_slice::<Value>(request_data) {
        Ok(Value::Array(values)) => {
            matches!(
                values.first(),
                Some(Value::ByteString(command)) if command.as_ref() == COMMAND_SHUTDOWN_SERVER.as_bytes()
            ) || matches!(
                values.first(),
                Some(Value::Utf8String(command)) if command == COMMAND_SHUTDOWN_SERVER
            )
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use futures::stream;
    use futures::stream::TryStreamExt;
    use tokio::io::duplex;
    use tokio_util::io::StreamReader;

    use super::*;

    #[cfg(unix)]
    #[test]
    fn connection_builder_paths() {
        let builder = Connector::new().unix_domain_socket("/some/path");
        assert_eq!(
            builder.endpoint,
            Some(Endpoint::UnixSocket(PathBuf::from("/some/path")))
        );
    }

    #[tokio::test]
    async fn test_decoder() {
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
            frame.extend_from_slice(&(payload_len as i32).to_le_bytes());
            frame.extend_from_slice(&[0, 0x05]);
            frame.extend_from_slice(&1_i32.to_le_bytes());
            frame.extend_from_slice(&[0x02, 0x05]);
            frame.extend_from_slice(&(string_len as i32).to_le_bytes());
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

    #[tokio::test]
    async fn test_decoder_accepts_independent_v1_frame() {
        let frame = b"\x00\x01\x05\x0d\x00\x00\x00\x01\x03\x01\x02\x03\x05value\x03*";
        let chunks = stream::iter([Result::<_, io::Error>::Ok(bytes::Bytes::from_static(frame))]);
        let reader = StreamReader::new(chunks);
        let frames: Vec<_> = FramedRead::new(reader, BserSplitter)
            .map_err(TaskError::from)
            .try_collect()
            .await
            .unwrap();

        assert_eq!(frames, vec![bytes::Bytes::from_static(frame)]);
    }

    #[test]
    fn test_decoder_err() {
        let mut bytes = BytesMut::new();

        bytes.extend_from_slice(&[0; 10]);
        let r1 = BserSplitter.decode(&mut bytes);
        assert!(matches!(r1, Err(TaskError::Deserialize { .. })));

        bytes.extend_from_slice(&[0; 10]);
        let r1 = BserSplitter.decode(&mut bytes);
        assert!(r1.is_err());
    }

    #[test]
    fn decoder_rejects_oversized_frames_before_reserving_memory() {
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
        let subscription = Subscription::<NameOnly> {
            name: "already-canceled".to_owned(),
            inner: Arc::new(Mutex::new(ClientInner { request_tx })),
            root: ResolvedRoot {
                root: PathBuf::from("/root"),
                relative: None,
                watcher: "test".to_owned(),
            },
            responses: notification_rx,
            canceled: true,
            _phantom: PhantomData,
        };
        subscription
            .cancel()
            .await
            .expect("cancellation is idempotent");
        assert!(request_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn subscription_overflow_cancels_after_accepted_notifications_drain() {
        let (stream, _peer) = duplex(64);
        let stream: Box<dyn ReadWriteStream> = Box::new(stream);
        let (reader, writer) = tokio::io::split(stream);
        let (request_tx, request_rx) = tokio::sync::mpsc::channel(1);
        let mut task = ClientTask {
            writer,
            reader: FramedRead::new(reader, BserSplitter),
            request_rx,
            request_queue: VecDeque::new(),
            waiting_response: false,
            expecting_disconnect: false,
            subscriptions: HashMap::new(),
        };

        let (notification_tx, notification_rx) =
            tokio::sync::mpsc::channel(SUBSCRIPTION_CHANNEL_CAPACITY);
        task.register_subscription("sub".to_owned(), notification_tx)
            .await;
        let mut subscription = Subscription::<NameOnly> {
            name: "sub".to_owned(),
            inner: Arc::new(Mutex::new(ClientInner { request_tx })),
            root: ResolvedRoot {
                root: PathBuf::from("/root"),
                relative: None,
                watcher: "test".to_owned(),
            },
            responses: notification_rx,
            canceled: false,
            _phantom: PhantomData,
        };

        let pdu = serde_bser::ser::serialize(
            Vec::new(),
            serde_json::json!({
                "version": "0.1.0",
                "subscription": "sub",
                "unilateral": true,
                "clock": "c:1:1",
                "files": [],
            }),
        )
        .expect("serialize subscription notification");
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

    #[cfg(unix)]
    #[tokio::test]
    async fn resolve_endpoint_prefers_unix_domain_field() {
        let unique = format!(
            "watchman-client-discovery-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&dir).unwrap();

        let script = dir.join("watchman-discovery");
        let args_log = dir.join("args.log");
        let payload = serde_bser::ser::serialize(
            Vec::new(),
            serde_json::json!({
                "version": "<version>",
                "sockname": "/tmp/legacy.sock",
                "unix_domain": "/tmp/preferred.sock",
            }),
        )
        .unwrap();
        let mut payload_hex = String::with_capacity(payload.len() * 2);
        for byte in &payload {
            use std::fmt::Write;

            let _ = write!(&mut payload_hex, "{byte:02x}");
        }

        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\n' \"$*\" > \"{}\"\npython3 - <<'PY'\nimport sys\nsys.stdout.buffer.write(bytes.fromhex('{}'))\nPY\n",
                args_log.display(),
                payload_hex,
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let mut perms = std::fs::metadata(&script).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script, perms).unwrap();
        }

        let endpoint = Connector::new()
            .watchman_cli_path(&script)
            .resolve_endpoint()
            .await
            .unwrap();

        assert_eq!(
            endpoint,
            Endpoint::UnixSocket(PathBuf::from("/tmp/preferred.sock"))
        );
        assert_eq!(
            std::fs::read_to_string(&args_log).unwrap().trim(),
            "--output-encoding bser-v2 get-sockname"
        );

        let _ = std::fs::remove_file(&script);
        let _ = std::fs::remove_file(&args_log);
        let _ = std::fs::remove_dir(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resolve_endpoint_reports_non_zero_get_sockname_exit() {
        let unique = format!(
            "watchman-client-discovery-error-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&dir).unwrap();

        let script = dir.join("watchman-discovery");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf 'boom on stderr\\n' >&2\nexit 3\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let mut perms = std::fs::metadata(&script).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script, perms).unwrap();
        }

        let err = Connector::new()
            .watchman_cli_path(&script)
            .resolve_endpoint()
            .await
            .expect_err("non-zero get-sockname exit should fail discovery");

        match err {
            Error::ConnectionDiscovery {
                reason,
                status,
                stderr,
                ..
            } => {
                assert_eq!(stderr, "boom on stderr\n");
                assert!(
                    reason.contains("exited unsuccessfully"),
                    "unexpected reason: {reason}"
                );
                assert_eq!(status.and_then(|status| status.code()), Some(3));
            }
            other => panic!("expected ConnectionDiscovery error, got {other:?}"),
        }

        let _ = std::fs::remove_file(&script);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn request_expects_disconnect_for_shutdown_server() {
        let mut shutdown_request = vec![];
        serde_bser::ser::serialize(&mut shutdown_request, ["shutdown-server"])
            .expect("serialize shutdown request");
        assert!(request_expects_disconnect(&shutdown_request));

        let mut version_request = vec![];
        serde_bser::ser::serialize(&mut version_request, ["version"])
            .expect("serialize version request");
        assert!(!request_expects_disconnect(&version_request));
    }

    #[tokio::test]
    async fn client_task_exits_cleanly_when_idle_connection_closes_after_client_drop() {
        let (stream, peer) = duplex(64);
        let stream: Box<dyn ReadWriteStream> = Box::new(stream);
        let (reader, writer) = tokio::io::split(stream);
        let (request_tx, request_rx) = tokio::sync::mpsc::channel(1);

        let mut task = ClientTask {
            writer,
            reader: FramedRead::new(reader, BserSplitter),
            request_rx,
            request_queue: VecDeque::new(),
            waiting_response: false,
            expecting_disconnect: false,
            subscriptions: HashMap::new(),
        };

        drop(request_tx);
        drop(peer);

        task.run().await.expect(
            "idle EOF after all client handles are dropped should be treated as a clean shutdown",
        );
    }

    #[tokio::test]
    async fn client_task_exits_cleanly_when_idle_server_closes_connection() {
        let (stream, peer) = duplex(64);
        let stream: Box<dyn ReadWriteStream> = Box::new(stream);
        let (reader, writer) = tokio::io::split(stream);
        let (_request_tx, request_rx) = tokio::sync::mpsc::channel(1);

        let mut task = ClientTask {
            writer,
            reader: FramedRead::new(reader, BserSplitter),
            request_rx,
            request_queue: VecDeque::new(),
            waiting_response: false,
            expecting_disconnect: false,
            subscriptions: HashMap::new(),
        };

        drop(peer);

        task.run().await.expect(
            "idle EOF after the server closes a completed connection should be treated as clean",
        );
    }

    #[tokio::test]
    async fn terminal_failure_errors_queued_requests_and_cancels_subscriptions() {
        let (stream, peer) = duplex(64);
        let stream: Box<dyn ReadWriteStream> = Box::new(stream);
        let (reader, writer) = tokio::io::split(stream);
        let (_request_tx, request_rx) = tokio::sync::mpsc::channel(1);
        let mut task = ClientTask {
            writer,
            reader: FramedRead::new(reader, BserSplitter),
            request_rx,
            request_queue: VecDeque::new(),
            waiting_response: false,
            expecting_disconnect: false,
            subscriptions: HashMap::new(),
        };

        let (notification_tx, mut notification_rx) =
            tokio::sync::mpsc::channel(SUBSCRIPTION_CHANNEL_CAPACITY);
        task.register_subscription("sub".to_owned(), notification_tx)
            .await;

        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        let mut request = vec![];
        serde_bser::ser::serialize(&mut request, ["version"]).expect("serialize version request");
        task.queue_request(SendRequest {
            buf: request,
            expects_disconnect: false,
            tx: response_tx,
        })
        .await
        .expect("queue request");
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
        let stream: Box<dyn ReadWriteStream> = Box::new(stream);
        let (reader, writer) = tokio::io::split(stream);
        let (_request_tx, request_rx) = tokio::sync::mpsc::channel(1);
        let mut task = ClientTask {
            writer,
            reader: FramedRead::new(reader, BserSplitter),
            request_rx,
            request_queue: VecDeque::new(),
            waiting_response: false,
            expecting_disconnect: false,
            subscriptions: HashMap::new(),
        };

        let (notification_tx, mut notification_rx) =
            tokio::sync::mpsc::channel(SUBSCRIPTION_CHANNEL_CAPACITY);
        task.register_subscription("sub".to_owned(), notification_tx)
            .await;

        let (version_tx, version_rx) = tokio::sync::oneshot::channel();
        let mut version_request = vec![];
        serde_bser::ser::serialize(&mut version_request, ["version"])
            .expect("serialize version request");
        task.queue_request(SendRequest {
            buf: version_request,
            expects_disconnect: false,
            tx: version_tx,
        })
        .await
        .expect("queue version request");

        let (roots_tx, roots_rx) = tokio::sync::oneshot::channel();
        let mut roots_request = vec![];
        serde_bser::ser::serialize(&mut roots_request, ["watch-list"])
            .expect("serialize watch-list request");
        task.queue_request(SendRequest {
            buf: roots_request,
            expects_disconnect: false,
            tx: roots_tx,
        })
        .await
        .expect("queue watch-list request");
        assert_eq!(task.request_queue.len(), 2);

        let run_task = tokio::spawn(async move { task.run().await });

        let unilateral = serde_bser::ser::serialize(
            Vec::new(),
            serde_json::json!({
                "version": "0.1.0",
                "subscription": "sub",
                "unilateral": true,
                "clock": "c:1:1",
                "files": [],
            }),
        )
        .expect("serialize unilateral notification");
        let version_response =
            serde_bser::ser::serialize(Vec::new(), serde_json::json!({"version": "1.2.3"}))
                .expect("serialize version response");
        let roots_response =
            serde_bser::ser::serialize(Vec::new(), serde_json::json!({"roots": []}))
                .expect("serialize watch-list response");

        peer.write_all(&unilateral).await.expect("write unilateral");
        peer.write_all(&version_response)
            .await
            .expect("write version response");
        peer.write_all(&roots_response)
            .await
            .expect("write watch-list response");

        match notification_rx.recv().await.expect("unilateral delivered") {
            SubscriptionNotification::Pdu(pdu) => assert_eq!(pdu, unilateral),
            _ => panic!("expected unilateral PDU"),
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
    async fn failed_subscribe_removes_subscription_routing_state() {
        let (request_tx, mut request_rx) = tokio::sync::mpsc::channel(1);
        let client = Client {
            inner: Arc::new(Mutex::new(ClientInner { request_tx })),
        };

        let driver = tokio::spawn(async move {
            async fn recv(request_rx: &mut Receiver<TaskItem>) -> TaskItem {
                tokio::time::timeout(std::time::Duration::from_secs(5), request_rx.recv())
                    .await
                    .expect("timed out waiting for client task message")
                    .expect("request channel closed")
            }
            let TaskItem::RegisterSubscription(name, _tx) = recv(&mut request_rx).await else {
                panic!("expected subscription registration");
            };
            let TaskItem::QueueRequest(request) = recv(&mut request_rx).await else {
                panic!("expected subscribe request");
            };
            request.respond(Err("simulated subscribe failure".to_owned()));
            let TaskItem::RemoveSubscription(removed) = recv(&mut request_rx).await else {
                panic!("expected routing cleanup after failed subscribe");
            };
            assert_eq!(removed, name);
        });

        let root = ResolvedRoot {
            root: PathBuf::from("/root"),
            relative: None,
            watcher: "test".to_owned(),
        };
        let result = client
            .subscribe::<NameOnly>(&root, SubscribeRequest::default())
            .await;
        assert!(result.is_err());
        driver.await.expect("driver completed");
    }
}
