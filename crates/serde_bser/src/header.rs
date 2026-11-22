/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! BSER wire constants and integer coding shared by the frame parser, serializer and deserializer.

pub const BSER_MAGIC: u8 = 0x00;
pub const BSER_VERSION_1: u8 = 0x01;
pub const BSER_VERSION_2: u8 = 0x02;
pub const BSER_V1_HEADER: &[u8] = &[BSER_MAGIC, BSER_VERSION_1, BSER_INT32];

pub const BSER_ARRAY: u8 = 0x00;
pub const BSER_OBJECT: u8 = 0x01;
pub const BSER_BYTESTRING: u8 = 0x02;
pub const BSER_INT8: u8 = 0x03;
pub const BSER_INT16: u8 = 0x04;
pub const BSER_INT32: u8 = 0x05;
pub const BSER_INT64: u8 = 0x06;
pub const BSER_REAL: u8 = 0x07;
pub const BSER_TRUE: u8 = 0x08;
pub const BSER_FALSE: u8 = 0x09;
pub const BSER_NULL: u8 = 0x0a;
pub const BSER_TEMPLATE: u8 = 0x0b;
pub const BSER_SKIP: u8 = 0x0c;
pub const BSER_UTF8STRING: u8 = 0x0d;

pub const BSER_CAP_DISABLE_UNICODE: u32 = 0x01;
pub const BSER_CAP_DISABLE_UNICODE_FOR_ERRORS: u32 = 0x02;

/// Number of payload bytes that follow an integer opcode, or `None` if the
/// opcode is not an integer.
pub fn int_width(opcode: u8) -> Option<usize> {
    match opcode {
        BSER_INT8 => Some(1),
        BSER_INT16 => Some(2),
        BSER_INT32 => Some(4),
        BSER_INT64 => Some(8),
        _ => None,
    }
}

/// Decode a little-endian signed integer of `int_width` bytes (at most 8).
pub fn decode_int(bytes: &[u8]) -> i64 {
    let negative = bytes.last().is_some_and(|byte| byte & 0x80 != 0);
    let mut extended = if negative { [0xff; 8] } else { [0; 8] };
    extended[..bytes.len()].copy_from_slice(bytes);
    i64::from_le_bytes(extended)
}

/// Append `value` using the narrowest BSER integer encoding that holds it.
pub fn encode_int(out: &mut Vec<u8>, value: i64) {
    if let Ok(value) = i8::try_from(value) {
        out.push(BSER_INT8);
        out.extend_from_slice(&value.to_le_bytes());
    } else if let Ok(value) = i16::try_from(value) {
        out.push(BSER_INT16);
        out.extend_from_slice(&value.to_le_bytes());
    } else if let Ok(value) = i32::try_from(value) {
        out.push(BSER_INT32);
        out.extend_from_slice(&value.to_le_bytes());
    } else {
        out.push(BSER_INT64);
        out.extend_from_slice(&value.to_le_bytes());
    }
}

pub fn header_byte_desc(byte: u8) -> String {
    match byte {
        BSER_ARRAY => "BSER_ARRAY".into(),
        BSER_OBJECT => "BSER_OBJECT".into(),
        BSER_BYTESTRING => "BSER_BYTESTRING".into(),
        BSER_INT8 => "BSER_INT8".into(),
        BSER_INT16 => "BSER_INT16".into(),
        BSER_INT32 => "BSER_INT32".into(),
        BSER_INT64 => "BSER_INT64".into(),
        BSER_REAL => "BSER_REAL".into(),
        BSER_TRUE => "BSER_TRUE".into(),
        BSER_FALSE => "BSER_FALSE".into(),
        BSER_NULL => "BSER_NULL".into(),
        BSER_TEMPLATE => "BSER_TEMPLATE".into(),
        BSER_SKIP => "BSER_SKIP".into(),
        BSER_UTF8STRING => "BSER_UTF8STRING".into(),
        ch => format!("unknown byte '{ch:?}'"),
    }
}
