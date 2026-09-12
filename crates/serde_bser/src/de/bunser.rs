/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Internal stateless code for handling BSER deserialization.

use anyhow::Context as _;
use byteorder::ByteOrder;
use byteorder::NativeEndian;

use crate::de::read::DeRead;
use crate::de::read::Reference;
use crate::errors::*;
use crate::header::*;

pub(crate) const MAX_CONTAINER_ITEMS: usize = 1_000_000;
pub(crate) const MAX_TEMPLATE_EXPANSION: usize = 1_000_000;

#[derive(Debug)]
pub struct Bunser<R> {
    read: R,
    scratch: Vec<u8>,
    payload_end: Option<usize>,
}

pub struct PduInfo {
    pub bser_version: u8,
    pub bser_capabilities: u32,
    pub len: i64,
    pub start: i64,
}

impl<'de, R> Bunser<R>
where
    R: DeRead<'de>,
{
    pub fn new(read: R) -> Self {
        Bunser {
            read,
            scratch: Vec::with_capacity(128),
            payload_end: None,
        }
    }

    /// Read the PDU off the stream. This should be called in the beginning.
    pub fn read_pdu(&mut self) -> Result<PduInfo> {
        let frame_start = self.read.read_count();
        let magic = self.read_bytes(2)?;
        let magic = magic.get_ref();
        let bser_version = match magic {
            [BSER_MAGIC, BSER_VERSION_1] => BSER_VERSION_1,
            [BSER_MAGIC, BSER_VERSION_2] => BSER_VERSION_2,
            _ => {
                return Err(Error::DeInvalidMagic {
                    magic: Vec::from(magic),
                });
            }
        };
        let bser_capabilities = if bser_version == BSER_VERSION_2 {
            self.read
                .next_u32(&mut self.scratch)
                .map_err(Error::de_reader_error)?
        } else {
            0
        };
        let len = self.check_next_int()?;
        if len < 0 {
            return Err(Error::DeInvalidLength {
                kind: "PDU payload".into(),
                length: len,
            });
        }
        let payload_len = usize::try_from(len).map_err(|_| Error::DeLengthTooLarge {
            kind: "PDU payload".into(),
            length: usize::MAX,
            max: crate::frame::MAX_FRAME_BYTES,
        })?;
        let payload_start = self.read.read_count();
        let frame_header_len =
            payload_start
                .checked_sub(frame_start)
                .ok_or_else(|| Error::DeCustom {
                    msg: "BSER frame offset overflow".into(),
                })?;
        let frame_len =
            frame_header_len
                .checked_add(payload_len)
                .ok_or_else(|| Error::DeLengthTooLarge {
                    kind: "BSER frame".into(),
                    length: payload_len,
                    max: crate::frame::MAX_FRAME_BYTES,
                })?;
        if frame_len > crate::frame::MAX_FRAME_BYTES {
            return Err(Error::DeLengthTooLarge {
                kind: "BSER frame".into(),
                length: frame_len,
                max: crate::frame::MAX_FRAME_BYTES,
            });
        }
        let start = payload_start;
        let payload_end =
            start
                .checked_add(payload_len)
                .ok_or_else(|| Error::DeLengthTooLarge {
                    kind: "PDU payload".into(),
                    length: payload_len,
                    max: crate::frame::MAX_FRAME_BYTES,
                })?;
        self.payload_end = Some(payload_end);
        let start = i64::try_from(start).map_err(|_| Error::DeLengthTooLarge {
            kind: "PDU start".into(),
            length: start,
            max: i64::MAX as usize,
        })?;
        Ok(PduInfo {
            bser_version,
            bser_capabilities,
            len,
            start,
        })
    }

    pub fn read_count(&self) -> i64 {
        self.read.read_count() as i64
    }

    pub fn end(&self, pdu_info: &PduInfo) -> Result<()> {
        let start = usize::try_from(pdu_info.start).map_err(|_| Error::DeInvalidLength {
            kind: "PDU start".into(),
            length: pdu_info.start,
        })?;
        let len = usize::try_from(pdu_info.len).map_err(|_| Error::DeInvalidLength {
            kind: "PDU payload".into(),
            length: pdu_info.len,
        })?;
        let expected = start
            .checked_add(len)
            .ok_or_else(|| Error::DeLengthTooLarge {
                kind: "PDU payload".into(),
                length: len,
                max: crate::frame::MAX_FRAME_BYTES,
            })?;
        if self.read.read_count() != expected {
            return Err(Error::DeEof {
                expected,
                read: self.read.read_count(),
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

    /// Return a borrowed or copied version of the next n bytes.
    #[inline]
    pub fn read_bytes<'s>(&'s mut self, len: i64) -> Result<Reference<'de, 's, [u8]>> {
        if len < 0 {
            return Err(Error::DeInvalidLength {
                kind: "byte string".into(),
                length: len,
            });
        }
        let len = usize::try_from(len).map_err(|_| Error::DeLengthTooLarge {
            kind: "byte string".into(),
            length: usize::MAX,
            max: crate::frame::MAX_FRAME_BYTES,
        })?;
        if len > crate::frame::MAX_FRAME_BYTES {
            return Err(Error::DeLengthTooLarge {
                kind: "byte string".into(),
                length: len,
                max: crate::frame::MAX_FRAME_BYTES,
            });
        }
        self.ensure_readable(len)?;
        self.read
            .next_bytes(len, &mut self.scratch)
            .map_err(Error::de_reader_error)
    }

    pub fn remaining_payload(&self) -> Option<usize> {
        self.payload_end
            .and_then(|end| end.checked_sub(self.read.read_count()))
    }

    pub fn check_count(&self, kind: &str, count: i64) -> Result<usize> {
        if count < 0 {
            return Err(Error::DeInvalidLength {
                kind: kind.into(),
                length: count,
            });
        }
        let count = usize::try_from(count).map_err(|_| Error::DeLengthTooLarge {
            kind: kind.into(),
            length: usize::MAX,
            max: MAX_CONTAINER_ITEMS,
        })?;
        if count > MAX_CONTAINER_ITEMS {
            return Err(Error::DeLengthTooLarge {
                kind: kind.into(),
                length: count,
                max: MAX_CONTAINER_ITEMS,
            });
        }
        if let Some(remaining) = self.remaining_payload() {
            if count > remaining {
                return Err(Error::DeEof {
                    expected: self.payload_end.unwrap_or(remaining),
                    read: self.read.read_count(),
                });
            }
        }
        Ok(count)
    }

    pub fn check_template_expansion(&self, key_count: usize, item_count: usize) -> Result<()> {
        if key_count == 0 {
            return Err(Error::DeCustom {
                msg: "BSER template must contain at least one key".into(),
            });
        }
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
        if let Some(remaining) = self.remaining_payload() {
            if item_count > remaining / key_count {
                return Err(Error::DeEof {
                    expected: self.payload_end.unwrap_or(remaining),
                    read: self.read.read_count(),
                });
            }
        }
        Ok(())
    }

    fn ensure_readable(&self, len: usize) -> Result<()> {
        let read = self.read.read_count();
        if let Some(end) = self.payload_end {
            let requested_end = read.checked_add(len).ok_or_else(|| Error::DeEof {
                expected: end,
                read,
            })?;
            if requested_end > end {
                return Err(Error::DeEof {
                    expected: end,
                    read,
                });
            }
        }
        Ok(())
    }

    /// Return the next i8 value. This assumes the caller already knows the next
    /// value is an i8.
    pub fn next_i8(&mut self) -> Result<i8> {
        self.peek()?;
        self.read.discard();
        let bytes = self
            .read_bytes(1)
            .context("error while reading i8")
            .map_err(Error::de_reader_error)?
            .get_ref();
        Ok(bytes[0] as i8)
    }

    /// Return the next i16 value. This assumes the caller already knows the
    /// next value is an i16.
    pub fn next_i16(&mut self) -> Result<i16> {
        self.peek()?;
        self.read.discard();
        let bytes = self
            .read_bytes(2)
            .context("error while reading i16")
            .map_err(Error::de_reader_error)?
            .get_ref();
        Ok(NativeEndian::read_i16(bytes))
    }

    /// Return the next i32 value. This assumes the caller already knows the
    /// next value is an i32.
    pub fn next_i32(&mut self) -> Result<i32> {
        self.peek()?;
        self.read.discard();
        let bytes = self
            .read_bytes(4)
            .context("error while reading i32")
            .map_err(Error::de_reader_error)?
            .get_ref();
        Ok(NativeEndian::read_i32(bytes))
    }

    /// Return the next i64 value. This assumes the caller already knows the
    /// next value is an i64.
    pub fn next_i64(&mut self) -> Result<i64> {
        self.peek()?;
        self.read.discard();
        let bytes = self
            .read_bytes(8)
            .context("error while reading i64")
            .map_err(Error::de_reader_error)?
            .get_ref();
        Ok(NativeEndian::read_i64(bytes))
    }

    /// Check and return the next integer value. Errors out if the next value is
    /// not actually an int.
    pub fn check_next_int(&mut self) -> Result<i64> {
        let value = match self.peek()? {
            BSER_INT8 => self.next_i8()? as i64,
            BSER_INT16 => self.next_i16()? as i64,
            BSER_INT32 => self.next_i32()? as i64,
            BSER_INT64 => self.next_i64()?,
            ch => {
                return Err(Error::DeInvalidStartByte {
                    kind: "integer".into(),
                    byte: ch,
                });
            }
        };

        Ok(value)
    }

    pub fn next_f64(&mut self) -> Result<f64> {
        self.peek()?;
        self.read.discard();
        let bytes = self
            .read_bytes(8)
            .context("error while reading f64")
            .map_err(Error::de_reader_error)?
            .get_ref();
        Ok(NativeEndian::read_f64(bytes))
    }
}
