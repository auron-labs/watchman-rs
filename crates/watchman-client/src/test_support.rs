/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Shared BSER test helpers for workspace integration tests.

use bytes::Bytes;
use bytes::BytesMut;
use tokio_util::codec::Decoder;

use crate::Error;
use crate::Value;
use crate::client::BserSplitter;
use crate::client::bunser;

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

#[expect(clippy::expect_used, reason = "a malformed fixture is a test bug")]
pub fn decode_hex_fixture(input: &str) -> Vec<u8> {
    let digits: Vec<_> = input
        .bytes()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect();
    assert_eq!(
        digits.len() % 2,
        0,
        "fixture hex must contain complete bytes"
    );
    digits
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let text = std::str::from_utf8(pair).expect("fixture hex must be ASCII");
            u8::from_str_radix(text, 16).expect("fixture hex must be valid")
        })
        .collect()
}
