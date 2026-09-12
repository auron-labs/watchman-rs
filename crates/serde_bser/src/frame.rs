/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Bounded BSER frame-header parsing shared by stream consumers.

use thiserror::Error;

use crate::header::*;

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

    let length_offset = if version == BSER_VERSION_1 { 2 } else { 6 };
    let Some((payload_len, payload_offset)) = parse_length_integer(buf, length_offset)? else {
        return Ok(None);
    };
    if payload_len < 0 {
        return Err(FrameError::NegativeLength {
            length: payload_len,
        });
    }
    let payload_len = usize::try_from(payload_len).map_err(|_| FrameError::LengthOverflow)?;
    let total_len = payload_offset
        .checked_add(payload_len)
        .ok_or(FrameError::LengthOverflow)?;
    if total_len > MAX_FRAME_BYTES {
        return Err(FrameError::FrameTooLarge { length: total_len });
    }
    Ok(Some(total_len))
}

fn parse_length_integer(buf: &[u8], offset: usize) -> Result<Option<(i64, usize)>, FrameError> {
    let Some(opcode) = buf.get(offset).copied() else {
        return Ok(None);
    };
    let width = match opcode {
        BSER_INT8 => 1,
        BSER_INT16 => 2,
        BSER_INT32 => 4,
        BSER_INT64 => 8,
        _ => return Err(FrameError::InvalidLengthOpcode { opcode }),
    };
    let Some(end) = offset.checked_add(width + 1) else {
        return Err(FrameError::LengthOverflow);
    };
    let Some(bytes) = buf.get(offset + 1..end) else {
        return Ok(None);
    };
    let value = match opcode {
        BSER_INT8 => i8::from_le_bytes([bytes[0]]) as i64,
        BSER_INT16 => {
            i16::from_le_bytes(bytes.try_into().map_err(|_| FrameError::LengthOverflow)?) as i64
        }
        BSER_INT32 => {
            i32::from_le_bytes(bytes.try_into().map_err(|_| FrameError::LengthOverflow)?) as i64
        }
        BSER_INT64 => i64::from_le_bytes(bytes.try_into().map_err(|_| FrameError::LengthOverflow)?),
        _ => return Err(FrameError::InvalidLengthOpcode { opcode }),
    };
    Ok(Some((value, end)))
}

#[cfg(test)]
mod tests {
    use super::{FrameError, parse_frame_length};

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

        let mut oversized = vec![0, 1, 0x06];
        oversized.extend_from_slice(&i64::MAX.to_le_bytes());
        assert!(matches!(
            parse_frame_length(&oversized),
            Err(FrameError::LengthOverflow | FrameError::FrameTooLarge { .. })
        ));
    }
}
