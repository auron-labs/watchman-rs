/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Independent BSER frame reader used by raw process-level tests. It is
//! intentionally a separate implementation from the crate decoder, so only
//! `daemon_lifecycle` includes it.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IndependentBserStringKind {
    Byte,
    Utf8,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IndependentBserString {
    pub kind: IndependentBserStringKind,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum IndependentBserValue {
    Array(Vec<IndependentBserValue>),
    Object(Vec<(IndependentBserString, IndependentBserValue)>),
    String(IndependentBserString),
    Integer(i64),
    Real(f64),
    Bool(bool),
    Null,
}

impl IndependentBserValue {
    pub fn object_field(&self, name: &[u8]) -> Option<&Self> {
        let Self::Object(entries) = self else {
            return None;
        };
        entries
            .iter()
            .find(|(key, _)| key.bytes == name)
            .map(|(_, value)| value)
    }

    pub fn as_array(&self) -> Option<&[Self]> {
        match self {
            Self::Array(values) => Some(values),
            _ => None,
        }
    }

    pub fn string(&self) -> Option<&IndependentBserString> {
        match self {
            Self::String(value) => Some(value),
            _ => None,
        }
    }

    pub fn as_integer(&self) -> Option<i64> {
        match self {
            Self::Integer(value) => Some(*value),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(*value),
            _ => None,
        }
    }

    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::String(value) => std::str::from_utf8(&value.bytes).ok(),
            _ => None,
        }
    }

    pub fn value_string_kinds(&self, kinds: &mut Vec<IndependentBserStringKind>) {
        match self {
            Self::Array(values) => {
                for value in values {
                    value.value_string_kinds(kinds);
                }
            }
            Self::Object(entries) => {
                for (_, value) in entries {
                    value.value_string_kinds(kinds);
                }
            }
            Self::String(value) => kinds.push(value.kind),
            Self::Integer(_) | Self::Real(_) | Self::Bool(_) | Self::Null => {}
        }
    }

    pub fn object_key_kinds(&self, kinds: &mut Vec<IndependentBserStringKind>) {
        match self {
            Self::Array(values) => {
                for value in values {
                    value.object_key_kinds(kinds);
                }
            }
            Self::Object(entries) => {
                for (key, value) in entries {
                    kinds.push(key.kind);
                    value.object_key_kinds(kinds);
                }
            }
            Self::String(_) | Self::Integer(_) | Self::Real(_) | Self::Bool(_) | Self::Null => {}
        }
    }
}

pub struct IndependentBserFrame {
    pub version: u8,
    pub capabilities: u32,
    pub value: IndependentBserValue,
}

pub fn decode_v2_frame(frame: &[u8]) -> IndependentBserFrame {
    let (version, capabilities, value) = decode_independent_bser_frame(frame).unwrap();
    assert_eq!(version, 2);
    IndependentBserFrame {
        version,
        capabilities,
        value,
    }
}

pub fn expected_normal_string_kind(capabilities: u32) -> IndependentBserStringKind {
    if capabilities & serde_bser::BSER_CAP_DISABLE_UNICODE != 0 {
        IndependentBserStringKind::Byte
    } else {
        IndependentBserStringKind::Utf8
    }
}

pub fn expected_error_string_kind(capabilities: u32) -> IndependentBserStringKind {
    if capabilities
        & (serde_bser::BSER_CAP_DISABLE_UNICODE | serde_bser::BSER_CAP_DISABLE_UNICODE_FOR_ERRORS)
        != 0
    {
        IndependentBserStringKind::Byte
    } else {
        IndependentBserStringKind::Utf8
    }
}

pub fn assert_v2_header_and_string_contract(
    frame: &IndependentBserFrame,
    capabilities: u32,
    expected_value_kind: IndependentBserStringKind,
) {
    assert_eq!(frame.version, 2);
    assert_eq!(frame.capabilities, capabilities);

    let mut value_kinds = Vec::new();
    frame.value.value_string_kinds(&mut value_kinds);
    assert!(
        !value_kinds.is_empty(),
        "response should contain a string value"
    );
    assert!(
        value_kinds.iter().all(|kind| *kind == expected_value_kind),
        "unexpected value string kinds: {value_kinds:?}"
    );

    let mut key_kinds = Vec::new();
    frame.value.object_key_kinds(&mut key_kinds);
    assert!(
        key_kinds
            .iter()
            .all(|kind| *kind == IndependentBserStringKind::Byte),
        "object keys must remain byte strings: {key_kinds:?}"
    );
}

pub fn decode_independent_bser_frame(
    frame: &[u8],
) -> Result<(u8, u32, IndependentBserValue), String> {
    let version = match frame.get(..2) {
        Some([0, 1]) => 1,
        Some([0, 2]) => 2,
        Some(header) => return Err(format!("unsupported BSER header: {header:?}")),
        None => return Err("BSER frame is shorter than its magic header".to_string()),
    };
    let (capabilities, length_offset) = if version == 2 {
        let bytes = frame
            .get(2..6)
            .ok_or_else(|| "BSER v2 frame is missing capabilities".to_string())?;
        (u32::from_le_bytes(bytes.try_into().unwrap()), 6)
    } else {
        (0, 2)
    };

    let mut cursor = length_offset;
    let payload_len = read_independent_wire_int(frame, &mut cursor)?;
    let payload_len = usize::try_from(payload_len)
        .map_err(|_| "BSER frame has a negative or overflowing payload length".to_string())?;
    let payload_end = cursor
        .checked_add(payload_len)
        .ok_or_else(|| "BSER frame payload length overflows usize".to_string())?;
    if payload_end != frame.len() {
        return Err(format!(
            "BSER frame length declares {payload_end} bytes but contains {}",
            frame.len()
        ));
    }

    let mut value_cursor = cursor;
    let value = read_independent_value(frame, &mut value_cursor, version == 2)?;
    if value_cursor != payload_end {
        return Err(format!(
            "BSER value ended at {value_cursor}, expected {payload_end}"
        ));
    }
    Ok((version, capabilities, value))
}

fn read_independent_value(
    data: &[u8],
    cursor: &mut usize,
    allow_utf8: bool,
) -> Result<IndependentBserValue, String> {
    let opcode = take_independent_bytes(data, cursor, 1)?[0];
    match opcode {
        0x00 => {
            let count = read_independent_count(data, cursor, "array")?;
            let mut values = Vec::new();
            for _ in 0..count {
                values.push(read_independent_value(data, cursor, allow_utf8)?);
            }
            Ok(IndependentBserValue::Array(values))
        }
        0x01 => {
            let count = read_independent_count(data, cursor, "object")?;
            let mut entries = Vec::new();
            for _ in 0..count {
                let key = read_independent_string(data, cursor, allow_utf8, "object key")?;
                let value = read_independent_value(data, cursor, allow_utf8)?;
                entries.push((key, value));
            }
            Ok(IndependentBserValue::Object(entries))
        }
        0x02 => Ok(IndependentBserValue::String(read_independent_string_body(
            data,
            cursor,
            IndependentBserStringKind::Byte,
            "byte string",
        )?)),
        0x03..=0x06 => Ok(IndependentBserValue::Integer(
            read_independent_integer_body(data, cursor, opcode)?,
        )),
        0x07 => {
            let bytes = take_independent_bytes(data, cursor, 8)?;
            let value = f64::from_le_bytes(bytes.try_into().unwrap());
            if !value.is_finite() {
                return Err("BSER real value is not finite".to_string());
            }
            Ok(IndependentBserValue::Real(value))
        }
        0x08 => Ok(IndependentBserValue::Bool(true)),
        0x09 => Ok(IndependentBserValue::Bool(false)),
        0x0a => Ok(IndependentBserValue::Null),
        0x0d if allow_utf8 => Ok(IndependentBserValue::String(read_independent_string_body(
            data,
            cursor,
            IndependentBserStringKind::Utf8,
            "UTF-8 string",
        )?)),
        0x0d => Err("BSER v1 does not allow Unicode-string opcodes".to_string()),
        opcode => Err(format!("unsupported BSER opcode {opcode:#x}")),
    }
}

fn read_independent_string(
    data: &[u8],
    cursor: &mut usize,
    allow_utf8: bool,
    label: &str,
) -> Result<IndependentBserString, String> {
    let opcode = take_independent_bytes(data, cursor, 1)?[0];
    let kind = match opcode {
        0x02 => IndependentBserStringKind::Byte,
        0x0d if allow_utf8 => IndependentBserStringKind::Utf8,
        0x0d => return Err("BSER v1 does not allow Unicode-string opcodes".to_string()),
        opcode => return Err(format!("{label} has invalid BSER opcode {opcode:#x}")),
    };
    read_independent_string_body(data, cursor, kind, label)
}

fn read_independent_string_body(
    data: &[u8],
    cursor: &mut usize,
    kind: IndependentBserStringKind,
    label: &str,
) -> Result<IndependentBserString, String> {
    let length = read_independent_count(data, cursor, label)?;
    let bytes = take_independent_bytes(data, cursor, length)?.to_vec();
    if kind == IndependentBserStringKind::Utf8 && std::str::from_utf8(&bytes).is_err() {
        return Err(format!("{label} is not valid UTF-8"));
    }
    Ok(IndependentBserString { kind, bytes })
}

fn read_independent_count(data: &[u8], cursor: &mut usize, label: &str) -> Result<usize, String> {
    let value = read_independent_wire_int(data, cursor)?;
    usize::try_from(value).map_err(|_| format!("{label} has a negative or overflowing length"))
}

fn read_independent_integer_body(
    data: &[u8],
    cursor: &mut usize,
    opcode: u8,
) -> Result<i64, String> {
    let width = match opcode {
        0x03 => 1,
        0x04 => 2,
        0x05 => 4,
        0x06 => 8,
        _ => return Err(format!("invalid integer opcode {opcode:#x}")),
    };
    let bytes = take_independent_bytes(data, cursor, width)?;
    Ok(match opcode {
        0x03 => i64::from(i8::from_le_bytes([bytes[0]])),
        0x04 => i64::from(i16::from_le_bytes(bytes.try_into().unwrap())),
        0x05 => i64::from(i32::from_le_bytes(bytes.try_into().unwrap())),
        0x06 => i64::from_le_bytes(bytes.try_into().unwrap()),
        _ => unreachable!(),
    })
}

fn read_independent_wire_int(data: &[u8], cursor: &mut usize) -> Result<i64, String> {
    let opcode = take_independent_bytes(data, cursor, 1)?[0];
    read_independent_integer_body(data, cursor, opcode)
}

fn take_independent_bytes<'a>(
    data: &'a [u8],
    cursor: &mut usize,
    length: usize,
) -> Result<&'a [u8], String> {
    let end = cursor
        .checked_add(length)
        .ok_or_else(|| "BSER value offset overflows usize".to_string())?;
    let bytes = data
        .get(*cursor..end)
        .ok_or_else(|| "BSER value is truncated".to_string())?;
    *cursor = end;
    Ok(bytes)
}
