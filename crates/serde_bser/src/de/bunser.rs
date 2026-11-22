/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Internal stateless code for handling BSER deserialization.

use crate::de::read::DeRead;
use crate::de::read::Reference;
use crate::errors::{Error, Result};
use crate::frame::MAX_FRAME_BYTES;
use crate::frame::checked_frame_len;
use crate::header::{BSER_MAGIC, BSER_VERSION_1, BSER_VERSION_2, decode_int, int_width};

pub(crate) const MAX_CONTAINER_ITEMS: usize = 1_000_000;
pub(crate) const MAX_TEMPLATE_EXPANSION: usize = 1_000_000;

#[derive(Debug)]
pub struct Bunser<R> {
    read: R,
    scratch: Vec<u8>,
    /// Absolute read position at which the PDU payload ends.
    payload_end: usize,
}

pub struct PduInfo {
    pub bser_version: u8,
    pub bser_capabilities: u32,
}

/// Validate a wire length: it must be non-negative and at most `max`.
fn checked_len(kind: &str, len: i64, max: usize) -> Result<usize> {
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

impl<'de, R> Bunser<R>
where
    R: DeRead<'de>,
{
    /// Read the PDU header from the start of `read`. Every later read is
    /// bounded by the payload length it declares.
    pub fn new(read: R) -> Result<(Self, PduInfo)> {
        let mut bunser = Bunser {
            read,
            scratch: Vec::with_capacity(128),
            payload_end: usize::MAX,
        };
        let info = bunser.read_pdu()?;
        Ok((bunser, info))
    }

    fn read_pdu(&mut self) -> Result<PduInfo> {
        let magic = self.take_bytes(2)?.get_ref();
        let bser_version = match magic {
            [BSER_MAGIC, BSER_VERSION_1] => BSER_VERSION_1,
            [BSER_MAGIC, BSER_VERSION_2] => BSER_VERSION_2,
            _ => {
                return Err(Error::DeInvalidMagic {
                    magic: magic.to_vec(),
                });
            }
        };
        let bser_capabilities = if bser_version == BSER_VERSION_2 {
            u32::from_le_bytes(self.read_array()?)
        } else {
            0
        };
        let payload_len = self.check_next_int()?;
        self.payload_end = checked_frame_len(self.read.read_count(), payload_len)?;
        Ok(PduInfo {
            bser_version,
            bser_capabilities,
        })
    }

    /// Check that the whole payload was consumed.
    pub fn end(&self) -> Result<()> {
        let read = self.read.read_count();
        if read != self.payload_end {
            return Err(Error::DeEof {
                expected: self.payload_end,
                read,
            });
        }
        Ok(())
    }

    #[inline]
    pub fn peek(&mut self) -> Result<u8> {
        self.ensure_readable(1)?;
        self.read.peek().map_err(Error::de_reader_error)
    }

    #[inline]
    pub fn discard(&mut self) {
        self.read.discard();
    }

    /// Return a borrowed or copied version of the next `len` bytes, where
    /// `len` is a length read off the wire.
    #[inline]
    pub fn read_bytes<'s>(&'s mut self, len: i64) -> Result<Reference<'de, 's, [u8]>> {
        let len = checked_len("byte string", len, MAX_FRAME_BYTES)?;
        self.take_bytes(len)
    }

    fn take_bytes<'s>(&'s mut self, len: usize) -> Result<Reference<'de, 's, [u8]>> {
        self.ensure_readable(len)?;
        self.read
            .next_bytes(len, &mut self.scratch)
            .map_err(Error::de_reader_error)
    }

    fn read_array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut array = [0; N];
        array.copy_from_slice(self.take_bytes(N)?.get_ref());
        Ok(array)
    }

    fn remaining_payload(&self) -> usize {
        self.payload_end.saturating_sub(self.read.read_count())
    }

    /// Validate an array, object or template item count. Every item takes at
    /// least one byte, so a count beyond the remaining payload is truncated.
    pub fn check_count(&self, kind: &str, count: i64) -> Result<usize> {
        let count = checked_len(kind, count, MAX_CONTAINER_ITEMS)?;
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
    pub fn check_template_expansion(&self, key_count: usize, item_count: usize) -> Result<()> {
        let expansion = key_count
            .checked_mul(item_count)
            .ok_or_else(|| Error::DeCustom {
                msg: "template expansion size overflow".into(),
            })?;
        if expansion > MAX_TEMPLATE_EXPANSION {
            return Err(Error::DeLengthTooLarge {
                kind: "template expansion".into(),
                length: expansion,
                max: MAX_TEMPLATE_EXPANSION,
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

    /// Read the next integer of any width. Errors out if the next value is
    /// not an integer.
    pub fn check_next_int(&mut self) -> Result<i64> {
        let opcode = self.peek()?;
        let width = int_width(opcode).ok_or(Error::DeInvalidStartByte {
            kind: "integer".into(),
            byte: opcode,
        })?;
        self.read.discard();
        Ok(decode_int(self.take_bytes(width)?.get_ref()))
    }

    /// Return the next f64 value. This assumes the caller already knows the
    /// next value is a real.
    pub fn next_f64(&mut self) -> Result<f64> {
        self.peek()?;
        self.read.discard();
        Ok(f64::from_le_bytes(self.read_array()?))
    }
}
