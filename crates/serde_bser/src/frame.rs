/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Bounded BSER frame-header parsing shared by stream consumers.

use thiserror::Error;

use crate::header::{BSER_MAGIC, BSER_VERSION_1, BSER_VERSION_2, decode_int, int_width};

/// Maximum size of one BSER frame, including its wire header.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Error, Eq, PartialEq)]
pub enum FrameError {
    #[error("invalid BSER frame header")]
    InvalidHeader,

    #[error("invalid BSER length opcode: {opcode:#x}")]
    InvalidLengthOpcode { opcode: u8 },

    #[error("invalid negative BSER payload length: {length}")]
    NegativeLength { length: i64 },

    #[error("BSER payload length overflow")]
    LengthOverflow,

    #[error("BSER frame exceeds maximum size: {length} bytes")]
    FrameTooLarge { length: usize },
}

/// Total frame size for a payload of `payload_len` bytes that starts
/// `header_len` bytes into the frame, checked against [`MAX_FRAME_BYTES`].
pub(crate) fn checked_frame_len(header_len: usize, payload_len: i64) -> Result<usize, FrameError> {
    if payload_len < 0 {
        return Err(FrameError::NegativeLength {
            length: payload_len,
        });
    }
    let total_len = usize::try_from(payload_len)
        .ok()
        .and_then(|payload_len| header_len.checked_add(payload_len))
        .ok_or(FrameError::LengthOverflow)?;
    if total_len > MAX_FRAME_BYTES {
        return Err(FrameError::FrameTooLarge { length: total_len });
    }
    Ok(total_len)
}

/// Parse the first BSER frame length from a possibly incomplete buffer.
///
/// `Ok(None)` means that more header or length bytes are needed. Once the
/// complete header and length declaration are present, the returned size is
/// the total frame size, even if the payload itself has not arrived yet.
pub fn parse_frame_length(buf: &[u8]) -> Result<Option<usize>, FrameError> {
    let Some(version) = buf.get(1).copied() else {
        return Ok(None);
    };
    if buf[0] != BSER_MAGIC || !matches!(version, BSER_VERSION_1 | BSER_VERSION_2) {
        return Err(FrameError::InvalidHeader);
    }

    // The length integer follows the magic and version, plus the 32-bit
    // capability mask in v2.
    let offset = if version == BSER_VERSION_1 { 2 } else { 6 };
    let Some(&opcode) = buf.get(offset) else {
        return Ok(None);
    };
    let width = int_width(opcode).ok_or(FrameError::InvalidLengthOpcode { opcode })?;
    let payload_offset = offset + 1 + width;
    let Some(bytes) = buf.get(offset + 1..payload_offset) else {
        return Ok(None);
    };
    checked_frame_len(payload_offset, decode_int(bytes)).map(Some)
}

#[cfg(test)]
mod tests {
    use super::{FrameError, MAX_FRAME_BYTES, parse_frame_length};

    #[test]
    fn parses_split_and_bounded_frame_lengths() {
        let mut frame = vec![0, 2, 0, 0, 0, 0, 0x05];
        frame.extend_from_slice(&1_i32.to_le_bytes());
        frame.push(0x08);

        for split in 0..11 {
            assert_eq!(parse_frame_length(&frame[..split]).unwrap(), None);
        }
        assert_eq!(parse_frame_length(&frame[..11]).unwrap(), Some(frame.len()));
        assert_eq!(parse_frame_length(&frame).unwrap(), Some(frame.len()));

        // v1 has no capability field: the length follows the two-byte magic.
        assert_eq!(
            parse_frame_length(&[0, 1, 0x03, 0x05]).unwrap(),
            Some(4 + 5)
        );
    }

    #[test]
    fn rejects_malformed_and_oversized_frame_headers() {
        assert_eq!(parse_frame_length(&[1, 2]), Err(FrameError::InvalidHeader));
        assert_eq!(parse_frame_length(&[0, 3]), Err(FrameError::InvalidHeader));
        assert_eq!(
            parse_frame_length(&[0, 1, 0x02]),
            Err(FrameError::InvalidLengthOpcode { opcode: 0x02 })
        );
        assert_eq!(
            parse_frame_length(&[0, 1, 0x03, 0xff]),
            Err(FrameError::NegativeLength { length: -1 })
        );

        let mut limit = vec![0, 1, 0x05];
        limit.extend_from_slice(&i32::try_from(MAX_FRAME_BYTES - 7).unwrap().to_le_bytes());
        assert_eq!(parse_frame_length(&limit), Ok(Some(MAX_FRAME_BYTES)));
        limit[3..].copy_from_slice(&i32::try_from(MAX_FRAME_BYTES - 6).unwrap().to_le_bytes());
        assert_eq!(
            parse_frame_length(&limit),
            Err(FrameError::FrameTooLarge {
                length: MAX_FRAME_BYTES + 1
            })
        );
    }
}
