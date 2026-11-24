/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use super::Deserializer;
use crate::de::read::DeRead;
use crate::de::read::Reference;
use crate::errors::{Error, Result};
use crate::frame::{FrameHeader, Limits, MAX_HEADER_BYTES, checked_len};
use crate::opcode::{BSER_REAL, decode_int, int_width};

/// Read the frame header from the start of `read`.
pub(super) fn read_header<'de, R: DeRead<'de>>(
    read: &mut R,
    scratch: &mut Vec<u8>,
    limits: Limits,
) -> Result<FrameHeader> {
    let mut header_bytes = Vec::with_capacity(MAX_HEADER_BYTES);
    loop {
        let byte = read
            .next_bytes(1, scratch)
            .map_err(Error::de_reader_error)?
            .get_ref()[0];
        header_bytes.push(byte);
        if let Some(header) = FrameHeader::parse(&header_bytes, limits)? {
            return Ok(header);
        }
    }
}

/// Reads bounded by the payload length the frame header declares.
impl<'de, R> Deserializer<R>
where
    R: DeRead<'de>,
{
    /// Check that the whole payload was consumed.
    pub(super) fn end(&self) -> Result<()> {
        let read = self.read.read_count();
        if read != self.payload_end {
            return Err(Error::DeEof {
                expected: self.payload_end,
                read,
            });
        }
        Ok(())
    }

    pub(super) fn peek(&mut self) -> Result<u8> {
        self.ensure_readable(1)?;
        self.read.peek().map_err(Error::de_reader_error)
    }

    pub(super) fn discard(&mut self) {
        self.read.discard();
    }

    /// Return a borrowed or copied version of the next `len` bytes, where
    /// `len` is a length read off the wire.
    pub(super) fn read_bytes<'s>(&'s mut self, len: i64) -> Result<Reference<'de, 's, [u8]>> {
        let len = checked_len("byte string", len, self.limits.max_frame_bytes)?;
        self.take_bytes(len)
    }

    fn take_bytes<'s>(&'s mut self, len: usize) -> Result<Reference<'de, 's, [u8]>> {
        self.ensure_readable(len)?;
        self.read
            .next_bytes(len, &mut self.scratch)
            .map_err(Error::de_reader_error)
    }

    fn remaining_payload(&self) -> usize {
        self.payload_end.saturating_sub(self.read.read_count())
    }

    /// Read an array, object or template item count. Every item takes at
    /// least one byte, so a count beyond the remaining payload is truncated.
    pub(super) fn next_count(&mut self, kind: &str) -> Result<usize> {
        let count = checked_len(kind, self.next_int()?, self.limits.max_items)?;
        if count > self.remaining_payload() {
            return Err(Error::DeEof {
                expected: self.payload_end,
                read: self.read.read_count(),
            });
        }
        Ok(count)
    }

    /// Bound the number of values a template of `item_count` rows expands to;
    /// each row carries one value or `BSER_SKIP` per key.
    pub(super) fn check_template_expansion(
        &self,
        key_count: usize,
        item_count: usize,
    ) -> Result<()> {
        let expansion = key_count
            .checked_mul(item_count)
            .ok_or_else(|| Error::DeCustom {
                msg: "template expansion size overflow".into(),
            })?;
        if expansion > self.limits.max_items {
            return Err(Error::DeLengthTooLarge {
                kind: "template expansion".into(),
                length: expansion,
                max: self.limits.max_items,
            });
        }
        if expansion > self.remaining_payload() {
            return Err(Error::DeEof {
                expected: self.payload_end,
                read: self.read.read_count(),
            });
        }
        Ok(())
    }

    fn ensure_readable(&self, len: usize) -> Result<()> {
        let read = self.read.read_count();
        match read.checked_add(len) {
            Some(requested_end) if requested_end <= self.payload_end => Ok(()),
            _ => Err(Error::DeEof {
                expected: self.payload_end,
                read,
            }),
        }
    }

    pub(super) fn next_int(&mut self) -> Result<i64> {
        let opcode = self.peek()?;
        let width = int_width(opcode).ok_or(Error::DeInvalidStartByte {
            kind: "integer".into(),
            byte: opcode,
        })?;
        self.discard();
        Ok(decode_int(self.take_bytes(width)?.get_ref()))
    }

    pub(super) fn next_f64(&mut self) -> Result<f64> {
        let opcode = self.peek()?;
        if opcode != BSER_REAL {
            return Err(Error::DeInvalidStartByte {
                kind: "real".into(),
                byte: opcode,
            });
        }
        self.discard();
        let mut bytes = [0; 8];
        bytes.copy_from_slice(self.take_bytes(8)?.get_ref());
        Ok(f64::from_le_bytes(bytes))
    }
}
