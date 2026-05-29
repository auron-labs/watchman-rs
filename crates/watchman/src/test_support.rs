/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use bytes::Bytes;
use bytes::BytesMut;
use std::sync::{Mutex, OnceLock};
use tokio_util::codec::Decoder;

use crate::Error;
use crate::Value;
use crate::client::BserSplitter;
use crate::client::bunser;

pub fn env_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

pub fn split_bser_frames(buf: &[u8]) -> Result<Vec<Bytes>, Error> {
    let mut splitter = BserSplitter;
    let mut bytes = BytesMut::from(buf);
    let mut frames = Vec::new();

    loop {
        match splitter.decode(&mut bytes) {
            Ok(Some(frame)) => frames.push(frame),
            Ok(None) => break,
            Err(err) => {
                return Err(Error::Deserialize {
                    source: anyhow::anyhow!(err),
                    data: bytes.to_vec(),
                });
            }
        }
    }

    Ok(frames)
}

pub fn decode_bser<T>(buf: &[u8]) -> Result<T, Error>
where
    T: serde::de::DeserializeOwned,
{
    bunser(buf)
}

pub fn decode_bser_value(buf: &[u8]) -> Result<Value, Error> {
    bunser(buf)
}
