/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The connection task: writes requests one at a time, splits the incoming
//! byte stream into BSER frames and routes each frame to its owner.

use serde_bser::frame::Limits;
use std::collections::HashMap;
use std::collections::VecDeque;

use bytes::Bytes;
use bytes::BytesMut;
use futures_util::stream::StreamExt;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc::Receiver;
use tokio::sync::mpsc::Sender;
use tokio::sync::mpsc::error::TrySendError;
use tokio_util::codec::Decoder;
use tokio_util::codec::FramedRead;

use crate::error::TaskError;
use crate::transport::ReadWriteStream;

pub(crate) const MAX_PENDING_SUBSCRIPTION_DATA: usize = 256;
pub(crate) const SUBSCRIPTION_CHANNEL_CAPACITY: usize = MAX_PENDING_SUBSCRIPTION_DATA + 1;

pub(crate) struct SendRequest {
    pub(crate) buf: Vec<u8>,
    pub(crate) tx: tokio::sync::oneshot::Sender<Result<Bytes, String>>,
}

impl SendRequest {
    fn respond(self, result: Result<Bytes, String>) {
        // The receiver is gone when the caller dropped its request future.
        let _ = self.tx.send(result);
    }
}

pub(crate) enum SubscriptionNotification {
    Pdu(Bytes),
    Canceled,
}

struct SubscriptionChannel {
    tx: Sender<SubscriptionNotification>,
    terminal: tokio::sync::mpsc::OwnedPermit<SubscriptionNotification>,
}

pub(crate) enum TaskItem {
    QueueRequest(SendRequest),
    RegisterSubscription(String, Sender<SubscriptionNotification>),
    RemoveSubscription(String),
}

pub(crate) struct BserSplitter;

impl Decoder for BserSplitter {
    type Item = Bytes;
    type Error = TaskError;

    fn decode(&mut self, buf: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        match serde_bser::frame::complete_frame_len(buf, Limits::RESPONSE) {
            Ok(Some(total_size)) => Ok(Some(buf.split_to(total_size).freeze())),
            Ok(None) => Ok(None),
            Err(_) => Err(TaskError::Deserialize),
        }
    }
}

/// Owns the connection. Requests are written one at a time and each response
/// completes the oldest queued request, so callers may issue requests
/// concurrently; unilateral subscription PDUs are routed by name.
pub(crate) struct ClientTask {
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
    pub(crate) fn new(stream: Box<dyn ReadWriteStream>, request_rx: Receiver<TaskItem>) -> Self {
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

    /// Runs until every client handle is gone or the connection fails. A
    /// failure is delivered to the pending requests and subscriptions, so
    /// there is nothing left to report to the caller of `run`.
    pub(crate) async fn run(&mut self) {
        if let Err(err) = self.run_loop().await {
            self.fail_all(&err);
        }
    }

    async fn run_loop(&mut self) -> Result<(), TaskError> {
        loop {
            tokio::select! {
                biased;
                pdu = self.reader.next() => {
                    match pdu {
                        Some(pdu) => self.process_pdu(pdu?).await?,
                        None if !self.waiting_response && self.request_queue.is_empty() => {
                            return Ok(())
                        }
                        None => return Err(TaskError::Eof),
                    }
                }
                task = self.request_rx.recv() => {
                    match task {
                        Some(TaskItem::QueueRequest(request)) => self.queue_request(request).await?,
                        Some(TaskItem::RegisterSubscription(name, tx)) => {
                            self.register_subscription(name, tx).await;
                        }
                        Some(TaskItem::RemoveSubscription(name)) => {
                            self.subscriptions.remove(&name);
                        }
                        None => {
                            // The server may already have closed its end.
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
                            return Ok(());
                        }
                    }
                }
            }
        }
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
        self.send_next_request().await
    }

    async fn process_pdu(&mut self, pdu: Bytes) -> Result<(), TaskError> {
        use serde::Deserialize;
        #[derive(Deserialize)]
        struct SubscriptionPdu {
            // Only its presence marks a unilateral PDU.
            #[serde(rename = "unilateral")]
            _unilateral: bool,
            subscription: String,
            #[serde(default)]
            canceled: bool,
        }

        // A subscription PDU for an unregistered name belongs to a subscription
        // that was already canceled or removed, and is dropped.
        if let Ok((unilateral, _)) =
            serde_bser::from_slice_with_limits::<SubscriptionPdu>(&pdu, Limits::RESPONSE)
        {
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

        self.send_next_request().await
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use tokio::io::duplex;

    use super::*;

    fn corpus_frame(hex_text: &str) -> Vec<u8> {
        hex::decode(hex_text.trim()).expect("corpus fixture is hex")
    }

    fn corpus_frames() -> [Vec<u8>; 2] {
        [
            corpus_frame(include_str!(
                "../../../tests/protocol-corpus/success-envelope.hex"
            )),
            corpus_frame(include_str!(
                "../../../tests/protocol-corpus/error-envelope.hex"
            )),
        ]
    }

    #[tokio::test]
    async fn framed_reader_yields_each_frame_for_any_chunking() {
        let frames = corpus_frames();
        let input = frames.concat();

        for chunk_size in [1, 2, 7, input.len()] {
            let (mut writer, reader) = duplex(chunk_size);
            let input = input.clone();
            tokio::spawn(async move { writer.write_all(&input).await.expect("write input") });

            let mut reader = FramedRead::new(reader, BserSplitter);
            let mut got = Vec::new();
            while let Some(frame) = reader.next().await {
                got.push(frame.expect("valid frame").to_vec());
            }
            assert_eq!(got, frames, "chunk size {chunk_size}");
        }
    }

    proptest! {
        /// Whatever the corruption, the splitter must not panic, must only
        /// hand out bytes that were in the input, and must not consume bytes
        /// it did not return.
        #[test]
        fn corrupted_frames_never_panic_the_splitter(
            edits in prop::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 1..=3),
            keep in any::<prop::sample::Index>(),
        ) {
            let mut input = corpus_frames().concat();
            for (at, byte) in edits {
                let index = at.index(input.len());
                input[index] = byte;
            }
            input.truncate(keep.index(input.len() + 1));

            let mut buf = BytesMut::from(input.as_slice());
            let mut consumed = 0;
            while let Ok(Some(frame)) = BserSplitter.decode(&mut buf) {
                prop_assert_eq!(&frame[..], &input[consumed..consumed + frame.len()]);
                consumed += frame.len();
            }
            prop_assert!(consumed <= input.len());
        }
    }
}
