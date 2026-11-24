/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io;

use serde::ser;

use crate::errors::{Error, Result};
use crate::opcode::{
    BSER_ARRAY, BSER_BYTESTRING, BSER_CAP_DISABLE_UNICODE, BSER_CAP_DISABLE_UNICODE_FOR_ERRORS,
    BSER_FALSE, BSER_MAGIC, BSER_NULL, BSER_OBJECT, BSER_REAL, BSER_TRUE, BSER_UTF8STRING,
    BSER_V1_HEADER, BSER_VERSION_1, BSER_VERSION_2, encode_int,
};

pub fn serialize<W, T>(mut writer: W, value: T) -> Result<W>
where
    W: io::Write,
    T: ser::Serialize,
{
    serialize_with_options(&mut writer, &value, SerializerOptions::v2(0))?;
    Ok(writer)
}

pub fn serialize_v1<W, T>(mut writer: W, value: T) -> Result<W>
where
    W: io::Write,
    T: ser::Serialize,
{
    serialize_with_options(&mut writer, &value, SerializerOptions::v1())?;
    Ok(writer)
}

/// Options controlling a BSER PDU's wire version and string representation.
///
/// BSER v1 has no capability field and always writes Rust strings as byte
/// strings. For v2, bit 0 disables Unicode strings and bit 1 additionally
/// disables them for error payloads. Object keys are always byte strings,
/// matching Watchman's wire format.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SerializerOptions {
    version: u8,
    capabilities: u32,
    error: bool,
}

impl SerializerOptions {
    pub const fn v1() -> Self {
        Self {
            version: BSER_VERSION_1,
            capabilities: 0,
            error: false,
        }
    }

    pub const fn v2(capabilities: u32) -> Self {
        Self {
            version: BSER_VERSION_2,
            capabilities,
            error: false,
        }
    }

    pub const fn v2_error(capabilities: u32) -> Self {
        Self {
            version: BSER_VERSION_2,
            capabilities,
            error: true,
        }
    }
}

/// Serialize a BSER PDU using an explicit version and capability mask.
///
/// The payload is encoded in memory first because the header carries its
/// length, so nothing is written if the value fails to serialize.
pub fn serialize_with_options<W, T>(
    mut writer: W,
    value: T,
    options: SerializerOptions,
) -> Result<W>
where
    W: io::Write,
    T: ser::Serialize,
{
    let mut serializer = Serializer {
        out: Vec::new(),
        options,
        serializing_map_key: false,
    };
    value.serialize(&mut serializer)?;
    let payload = serializer.out;

    let mut header = Vec::with_capacity(16);
    if options.version == BSER_VERSION_1 {
        let len = i32::try_from(payload.len()).map_err(|_| Error::SerCustom {
            msg: format!(
                "BSER v1 payload too large for i32 length: {}",
                payload.len()
            ),
        })?;
        header.extend_from_slice(BSER_V1_HEADER);
        header.extend_from_slice(&len.to_le_bytes());
    } else {
        header.extend_from_slice(&[BSER_MAGIC, BSER_VERSION_2]);
        header.extend_from_slice(&options.capabilities.to_le_bytes());
        encode_int(&mut header, collection_len(payload.len()));
    }
    writer.write_all(&header)?;
    writer.write_all(&payload)?;
    Ok(writer)
}

#[expect(
    clippy::cast_possible_wrap,
    reason = "in-memory lengths never exceed isize::MAX"
)]
fn collection_len(len: usize) -> i64 {
    len as i64
}

struct Serializer {
    out: Vec<u8>,
    options: SerializerOptions,
    serializing_map_key: bool,
}

impl Serializer {
    fn serialize_map_key<T>(&mut self, value: &T) -> Result<()>
    where
        T: ?Sized + ser::Serialize,
    {
        let was_map_key = self.serializing_map_key;
        self.serializing_map_key = true;
        let result = value.serialize(&mut *self);
        self.serializing_map_key = was_map_key;
        result
    }

    fn put_len(&mut self, len: usize) {
        encode_int(&mut self.out, collection_len(len));
    }

    /// Open the single-entry object `{variant: <payload>}` that wraps the
    /// payload of a non-unit enum variant.
    fn begin_variant_object(&mut self, variant: &'static str) -> Result<()> {
        self.out.push(BSER_OBJECT);
        self.put_len(1);
        self.serialize_map_key(variant)
    }
}

impl<'a> ser::Serializer for &'a mut Serializer {
    type Ok = ();
    type Error = Error;

    type SerializeSeq = Compound<'a>;
    type SerializeTuple = Compound<'a>;
    type SerializeTupleStruct = Compound<'a>;
    type SerializeTupleVariant = Compound<'a>;
    type SerializeMap = Compound<'a>;
    type SerializeStruct = Compound<'a>;
    type SerializeStructVariant = Compound<'a>;

    fn serialize_bool(self, value: bool) -> Result<()> {
        self.out.push(if value { BSER_TRUE } else { BSER_FALSE });
        Ok(())
    }

    fn serialize_i8(self, v: i8) -> Result<()> {
        self.serialize_i64(v.into())
    }

    fn serialize_i16(self, v: i16) -> Result<()> {
        self.serialize_i64(v.into())
    }

    fn serialize_i32(self, v: i32) -> Result<()> {
        self.serialize_i64(v.into())
    }

    fn serialize_i64(self, v: i64) -> Result<()> {
        encode_int(&mut self.out, v);
        Ok(())
    }

    fn serialize_u8(self, v: u8) -> Result<()> {
        self.serialize_i64(v.into())
    }

    fn serialize_u16(self, v: u16) -> Result<()> {
        self.serialize_i64(v.into())
    }

    fn serialize_u32(self, v: u32) -> Result<()> {
        self.serialize_i64(v.into())
    }

    fn serialize_u64(self, v: u64) -> Result<()> {
        match i64::try_from(v) {
            Ok(v) => self.serialize_i64(v),
            Err(_) => Err(Error::SerU64TooBig { v }),
        }
    }

    fn serialize_f32(self, v: f32) -> Result<()> {
        self.serialize_f64(v.into())
    }

    fn serialize_f64(self, v: f64) -> Result<()> {
        self.out.push(BSER_REAL);
        self.out.extend_from_slice(&v.to_le_bytes());
        Ok(())
    }

    fn serialize_char(self, v: char) -> Result<()> {
        self.serialize_str(v.encode_utf8(&mut [0; 4]))
    }

    fn serialize_str(self, v: &str) -> Result<()> {
        let options = self.options;
        let as_bytes = self.serializing_map_key
            || options.version == BSER_VERSION_1
            || options.capabilities & BSER_CAP_DISABLE_UNICODE != 0
            || (options.error && options.capabilities & BSER_CAP_DISABLE_UNICODE_FOR_ERRORS != 0);
        self.out.push(if as_bytes {
            BSER_BYTESTRING
        } else {
            BSER_UTF8STRING
        });
        self.put_len(v.len());
        self.out.extend_from_slice(v.as_bytes());
        Ok(())
    }

    fn serialize_bytes(self, v: &[u8]) -> Result<()> {
        self.out.push(BSER_BYTESTRING);
        self.put_len(v.len());
        self.out.extend_from_slice(v);
        Ok(())
    }

    fn serialize_unit(self) -> Result<()> {
        self.out.push(BSER_NULL);
        Ok(())
    }

    fn serialize_unit_struct(self, _name: &'static str) -> Result<()> {
        self.serialize_unit()
    }

    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
    ) -> Result<()> {
        self.serialize_str(variant)
    }

    fn serialize_newtype_struct<T>(self, _name: &'static str, value: &T) -> Result<()>
    where
        T: ?Sized + ser::Serialize,
    {
        value.serialize(self)
    }

    fn serialize_newtype_variant<T>(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<()>
    where
        T: ?Sized + ser::Serialize,
    {
        self.begin_variant_object(variant)?;
        value.serialize(self)
    }

    fn serialize_none(self) -> Result<()> {
        self.serialize_unit()
    }

    fn serialize_some<T>(self, value: &T) -> Result<()>
    where
        T: ?Sized + ser::Serialize,
    {
        value.serialize(self)
    }

    fn serialize_seq(self, len: Option<usize>) -> Result<Self::SerializeSeq> {
        match len {
            None => Err(Error::SerNeedSize { kind: "sequence" }),
            Some(len) => self.serialize_tuple(len),
        }
    }

    fn serialize_tuple(self, len: usize) -> Result<Self::SerializeTuple> {
        self.out.push(BSER_ARRAY);
        self.put_len(len);
        Ok(Compound::new(self, len))
    }

    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        len: usize,
    ) -> Result<Self::SerializeTupleStruct> {
        self.serialize_tuple(len)
    }

    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Self::SerializeTupleVariant> {
        self.begin_variant_object(variant)?;
        self.serialize_tuple(len)
    }

    fn serialize_map(self, len: Option<usize>) -> Result<Self::SerializeMap> {
        match len {
            None => Err(Error::SerNeedSize { kind: "map" }),
            Some(len) => self.serialize_struct("", len),
        }
    }

    fn serialize_struct(self, _name: &'static str, len: usize) -> Result<Self::SerializeStruct> {
        // BSER objects are serialized as <BSER_OBJECT><len>(<key><value>...).
        self.out.push(BSER_OBJECT);
        self.put_len(len);
        Ok(Compound::new(self, len))
    }

    fn serialize_struct_variant(
        self,
        name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Self::SerializeStructVariant> {
        self.begin_variant_object(variant)?;
        self.serialize_struct(name, len)
    }
}

/// The header of an array or object is written before its elements, so the
/// length hint serde supplies must match the number of elements actually
/// written.
struct Compound<'a> {
    ser: &'a mut Serializer,
    expected: usize,
    written: usize,
}

impl<'a> Compound<'a> {
    fn new(ser: &'a mut Serializer, expected: usize) -> Self {
        Compound {
            ser,
            expected,
            written: 0,
        }
    }

    fn finish(self) -> Result<()> {
        if self.written == self.expected {
            return Ok(());
        }
        Err(Error::SerCustom {
            msg: format!(
                "serialized {} elements but the declared length was {}",
                self.written, self.expected
            ),
        })
    }
}

macro_rules! impl_compound {
    ($trait:ty, $fn:ident) => {
        impl<'a> $trait for Compound<'a> {
            type Ok = ();
            type Error = Error;

            fn $fn<T>(&mut self, value: &T) -> Result<()>
            where
                T: ?Sized + ser::Serialize,
            {
                self.written += 1;
                value.serialize(&mut *self.ser)
            }

            fn end(self) -> Result<()> {
                self.finish()
            }
        }
    };
}

impl_compound!(ser::SerializeSeq, serialize_element);
impl_compound!(ser::SerializeTuple, serialize_element);
impl_compound!(ser::SerializeTupleStruct, serialize_field);
impl_compound!(ser::SerializeTupleVariant, serialize_field);

impl ser::SerializeMap for Compound<'_> {
    type Ok = ();
    type Error = Error;

    fn serialize_key<T>(&mut self, value: &T) -> Result<()>
    where
        T: ?Sized + ser::Serialize,
    {
        self.written += 1;
        self.ser.serialize_map_key(value)
    }

    fn serialize_value<T>(&mut self, value: &T) -> Result<()>
    where
        T: ?Sized + ser::Serialize,
    {
        value.serialize(&mut *self.ser)
    }

    fn end(self) -> Result<()> {
        self.finish()
    }
}

macro_rules! impl_compound_struct {
    ($trait:ty) => {
        impl<'a> $trait for Compound<'a> {
            type Ok = ();
            type Error = Error;

            fn serialize_field<T>(&mut self, key: &'static str, value: &T) -> Result<()>
            where
                T: ?Sized + ser::Serialize,
            {
                ser::SerializeMap::serialize_key(self, key)?;
                ser::SerializeMap::serialize_value(self, value)
            }

            fn end(self) -> Result<()> {
                ser::SerializeMap::end(self)
            }
        }
    };
}

impl_compound_struct!(ser::SerializeStruct);
impl_compound_struct!(ser::SerializeStructVariant);
