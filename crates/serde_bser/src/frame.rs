/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! BSER frame headers, parsed identically for buffered and streamed input.

use crate::errors::{Error, Result};
use crate::opcode::{BSER_MAGIC, BSER_VERSION_1, BSER_VERSION_2, decode_int, int_width};

/// Maximum size of one BSER request frame, including its wire header.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Maximum number of items in one decoded array, object or template, and of
/// values a template expands to, in a request.
pub const MAX_REQUEST_ITEMS: usize = 1_000_000;

/// How much a decoder accepts from its peer. Nesting depth is always limited.
///
/// A server bounds what an unauthenticated client can make it buffer, while a
/// client reading its own server's reply has no reason to refuse a large
/// result. Neither bound is used to size an allocation ahead of the data.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Limits {
    /// Largest frame, wire header included, and largest single string.
    pub max_frame_bytes: usize,
    /// Largest item count of one array, object or template, and largest number
    /// of values a template expands to.
    pub max_items: usize,
}

impl Limits {
    /// For a daemon decoding requests: [`MAX_FRAME_BYTES`] and
    /// [`MAX_REQUEST_ITEMS`].
    pub const REQUEST: Self = Self {
        max_frame_bytes: MAX_FRAME_BYTES,
        max_items: MAX_REQUEST_ITEMS,
    };

    /// For a client decoding responses, which can carry any number of files.
    pub const RESPONSE: Self = Self {
        max_frame_bytes: usize::MAX,
        max_items: usize::MAX,
    };
}

/// Magic, version, a v2 capability mask, a length opcode and a 64-bit length.
pub(crate) const MAX_HEADER_BYTES: usize = 2 + 4 + 1 + 8;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameHeader {
    pub version: u8,
    /// Always 0 for v1, which has no capability field.
    pub capabilities: u32,
    /// Size of the whole frame, header included.
    pub total_len: usize,
}

impl FrameHeader {
    /// Parse the header at the start of a possibly incomplete buffer.
    ///
    /// `Ok(None)` means more bytes are needed. Once the header is complete,
    /// `total_len` is known even if the payload has not arrived yet.
    pub fn parse(buf: &[u8], limits: Limits) -> Result<Option<Self>> {
        let Some(&version) = buf.get(1) else {
            return Ok(None);
        };
        if buf[0] != BSER_MAGIC || !matches!(version, BSER_VERSION_1 | BSER_VERSION_2) {
            return Err(Error::DeInvalidMagic {
                magic: buf[..2].to_vec(),
            });
        }

        // v2 has a 32-bit capability mask between the version and the length.
        let (capabilities, length_offset) = if version == BSER_VERSION_1 {
            (0, 2)
        } else {
            let Some(mask) = buf.get(2..).and_then(<[u8]>::first_chunk::<4>) else {
                return Ok(None);
            };
            (u32::from_le_bytes(*mask), 6)
        };

        let Some(&opcode) = buf.get(length_offset) else {
            return Ok(None);
        };
        let width = int_width(opcode).ok_or(Error::DeInvalidStartByte {
            kind: "integer".into(),
            byte: opcode,
        })?;
        let header_len = length_offset + 1 + width;
        let Some(length) = buf.get(length_offset + 1..header_len) else {
            return Ok(None);
        };
        let payload_len = checked_len(
            "PDU payload",
            decode_int(length),
            limits.max_frame_bytes.saturating_sub(header_len),
        )?;
        Ok(Some(Self {
            version,
            capabilities,
            total_len: header_len + payload_len,
        }))
    }
}

/// Size of the first frame in `buf`, or `None` until all of it has arrived.
pub fn complete_frame_len(buf: &[u8], limits: Limits) -> Result<Option<usize>> {
    Ok(FrameHeader::parse(buf, limits)?
        .map(|header| header.total_len)
        .filter(|&total_len| buf.len() >= total_len))
}

/// Validate a length read off the wire: non-negative and at most `max`.
pub(crate) fn checked_len(kind: &str, len: i64, max: usize) -> Result<usize> {
    if len < 0 {
        return Err(Error::DeInvalidLength {
            kind: kind.into(),
            length: len,
        });
    }
    match usize::try_from(len) {
        Ok(len) if len <= max => Ok(len),
        parsed => Err(Error::DeLengthTooLarge {
            kind: kind.into(),
            length: parsed.unwrap_or(usize::MAX),
            max,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::{FrameHeader, Limits, MAX_FRAME_BYTES, complete_frame_len};
    use crate::Error;

    #[test]
    fn parses_split_frame_headers() {
        let mut frame = vec![0, 2, 3, 0, 0, 0, 0x05];
        frame.extend_from_slice(&1_i32.to_le_bytes());
        frame.push(0x08);

        for split in 0..11 {
            assert_eq!(
                FrameHeader::parse(&frame[..split], Limits::REQUEST).unwrap(),
                None
            );
        }
        let header = FrameHeader::parse(&frame[..11], Limits::REQUEST)
            .unwrap()
            .unwrap();
        assert_eq!(
            (header.version, header.capabilities, header.total_len),
            (2, 3, frame.len())
        );

        // v1 has no capability field: the length follows the two-byte magic.
        let header = FrameHeader::parse(&[0, 1, 0x03, 0x05], Limits::REQUEST)
            .unwrap()
            .unwrap();
        assert_eq!(
            (header.version, header.capabilities, header.total_len),
            (1, 0, 4 + 5)
        );
    }

    #[test]
    fn complete_frame_len_waits_for_the_whole_frame() {
        let frame = [0, 1, 0x03, 0x02, 0x08, 0x08];
        assert_eq!(
            complete_frame_len(&frame[..5], Limits::REQUEST).unwrap(),
            None
        );
        assert_eq!(
            complete_frame_len(&frame, Limits::REQUEST).unwrap(),
            Some(6)
        );
        let mut coalesced = frame.to_vec();
        coalesced.push(0);
        assert_eq!(
            complete_frame_len(&coalesced, Limits::REQUEST).unwrap(),
            Some(6)
        );
    }

    #[test]
    fn rejects_malformed_frame_headers() {
        assert!(matches!(
            FrameHeader::parse(&[1, 2], Limits::REQUEST),
            Err(Error::DeInvalidMagic { .. })
        ));
        assert!(matches!(
            FrameHeader::parse(&[0, 3], Limits::REQUEST),
            Err(Error::DeInvalidMagic { .. })
        ));
        assert!(matches!(
            FrameHeader::parse(&[0, 1, 0x02], Limits::REQUEST),
            Err(Error::DeInvalidStartByte { byte: 0x02, .. })
        ));
        assert!(matches!(
            FrameHeader::parse(&[0, 1, 0x03, 0xff], Limits::REQUEST),
            Err(Error::DeInvalidLength { length: -1, .. })
        ));
    }

    #[test]
    fn frame_limit_includes_the_header() {
        let mut v1 = vec![0, 1, 0x05];
        v1.extend_from_slice(&i32::try_from(MAX_FRAME_BYTES - 7).unwrap().to_le_bytes());
        assert_eq!(
            FrameHeader::parse(&v1, Limits::REQUEST)
                .unwrap()
                .unwrap()
                .total_len,
            MAX_FRAME_BYTES
        );

        v1[3..].copy_from_slice(&i32::try_from(MAX_FRAME_BYTES - 6).unwrap().to_le_bytes());
        assert!(matches!(
            FrameHeader::parse(&v1, Limits::REQUEST),
            Err(Error::DeLengthTooLarge { .. })
        ));

        let mut v2 = vec![0, 2, 0, 0, 0, 0, 0x06];
        v2.extend_from_slice(&i64::MAX.to_le_bytes());
        assert!(matches!(
            FrameHeader::parse(&v2, Limits::REQUEST),
            Err(Error::DeLengthTooLarge { .. })
        ));
    }
}
