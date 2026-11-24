/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

mod map;
mod payload;
mod read;
mod seq;
mod template;
mod variant;

use std::fmt;
use std::io;
use std::str;

use serde::de;
use serde::forward_to_deserialize_any;

use self::read::{DeRead, IoRead, Reference, SliceRead};
use crate::errors::{Error, Result};
use crate::frame::{FrameHeader, Limits};
use crate::opcode::{
    BSER_ARRAY, BSER_BYTESTRING, BSER_FALSE, BSER_INT8, BSER_INT16, BSER_INT32, BSER_INT64,
    BSER_NULL, BSER_OBJECT, BSER_REAL, BSER_TEMPLATE, BSER_TRUE, BSER_UTF8STRING,
};

const MAX_DEPTH: usize = 128;

pub(crate) struct Deserializer<R> {
    read: R,
    limits: Limits,
    scratch: Vec<u8>,
    header: FrameHeader,
    /// Absolute read position at which the PDU payload ends.
    payload_end: usize,
    remaining_depth: usize,
}

fn from_trait<'de, R, T>(read: R, limits: Limits) -> Result<(T, FrameHeader)>
where
    R: DeRead<'de>,
    T: de::Deserialize<'de>,
{
    let mut d = Deserializer::new(read, limits)?;
    let value = de::Deserialize::deserialize(&mut d)?;
    d.end()?;
    Ok((value, d.header))
}

/// Decode one BSER v1 or v2 frame within [`Limits::REQUEST`].
///
/// Decoding a peer's response needs [`from_slice_with_limits`] with
/// [`Limits::RESPONSE`]; this entry point would cap it at the request size.
pub fn from_slice<'de, T>(slice: &'de [u8]) -> Result<T>
where
    T: de::Deserialize<'de>,
{
    from_slice_with_header(slice).map(|(value, _)| value)
}

/// Decode one BSER frame within [`Limits::REQUEST`] and return its header,
/// which carries the wire version and capabilities negotiated by the sender.
pub fn from_slice_with_header<'de, T>(slice: &'de [u8]) -> Result<(T, FrameHeader)>
where
    T: de::Deserialize<'de>,
{
    from_slice_with_limits(slice, Limits::REQUEST)
}

/// Decode one BSER frame within `limits` and return its header.
pub fn from_slice_with_limits<'de, T>(slice: &'de [u8], limits: Limits) -> Result<(T, FrameHeader)>
where
    T: de::Deserialize<'de>,
{
    from_trait(SliceRead::new(slice), limits)
}

/// Decode one BSER frame from `rdr` within [`Limits::REQUEST`].
pub fn from_reader<R, T>(rdr: R) -> Result<T>
where
    R: io::Read,
    T: de::DeserializeOwned,
{
    from_trait(IoRead::new(rdr), Limits::REQUEST).map(|(value, _)| value)
}

impl<'de, R> Deserializer<R>
where
    R: DeRead<'de>,
{
    fn new(read: R, limits: Limits) -> Result<Self> {
        let mut read = read;
        let mut scratch = Vec::with_capacity(128);
        let header = payload::read_header(&mut read, &mut scratch, limits)?;
        Ok(Deserializer {
            read,
            limits,
            scratch,
            payload_end: header.total_len,
            header,
            remaining_depth: MAX_DEPTH,
        })
    }

    fn recurse<T>(
        &mut self,
        kind: fmt::Arguments<'_>,
        f: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        if self.remaining_depth == 0 {
            return Err(Error::DeRecursionLimitExceeded {
                kind: kind.to_string(),
            });
        }
        self.remaining_depth -= 1;
        let result = f(self);
        self.remaining_depth += 1;
        result
    }

    fn parse_value<V>(&mut self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        let opcode = self.peek()?;
        match opcode {
            BSER_ARRAY => self.recurse(format_args!("array"), |de| {
                de.discard();
                let nitems = de.next_count("array item count")?;
                visitor.visit_seq(seq::SeqAccess::new(de, nitems))
            }),
            BSER_OBJECT => self.recurse(format_args!("object"), |de| {
                de.discard();
                let nitems = de.next_count("object item count")?;
                visitor.visit_map(map::MapAccess::new(de, nitems))
            }),
            BSER_TRUE | BSER_FALSE => {
                self.discard();
                visitor.visit_bool(opcode == BSER_TRUE)
            }
            BSER_NULL => {
                self.discard();
                visitor.visit_unit()
            }
            BSER_BYTESTRING => self.visit_bytestring(visitor),
            BSER_UTF8STRING => self.visit_utf8string(visitor),
            BSER_TEMPLATE => self.recurse(format_args!("template"), |de| {
                de.discard();

                let keys: Vec<template::Key<'de>> = de::Deserialize::deserialize(&mut *de)?;
                template::validate_keys(&keys)?;
                let nitems = de.next_count("template item count")?;
                de.check_template_expansion(keys.len(), nitems)?;
                visitor.visit_seq(template::Template::new(de, keys, nitems))
            }),
            BSER_REAL => visitor.visit_f64(self.next_f64()?),
            // The visitor is told the wire width, which serde's primitive
            // visitors and untagged-enum buffering both observe.
            BSER_INT8 | BSER_INT16 | BSER_INT32 | BSER_INT64 => {
                let value = self.next_int()?;
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "the value was decoded at this opcode's width"
                )]
                match opcode {
                    BSER_INT8 => visitor.visit_i8(value as i8),
                    BSER_INT16 => visitor.visit_i16(value as i16),
                    BSER_INT32 => visitor.visit_i32(value as i32),
                    _ => visitor.visit_i64(value),
                }
            }
            ch => Err(Error::DeInvalidStartByte {
                kind: "next item".into(),
                byte: ch,
            }),
        }
    }

    fn visit_bytestring<V>(&mut self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        self.discard();
        let len = self.next_int()?;
        match self.read_bytes(len)? {
            Reference::Borrowed(s) => visitor.visit_borrowed_bytes(s),
            Reference::Copied(s) => visitor.visit_bytes(s),
        }
    }

    fn visit_utf8string<V>(&mut self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        self.discard();
        let len = self.next_int()?;
        let invalid_utf8 = |source| Error::DeInvalidUtf8 { source };
        match self.read_bytes(len)? {
            Reference::Borrowed(s) => {
                visitor.visit_borrowed_str(str::from_utf8(s).map_err(invalid_utf8)?)
            }
            Reference::Copied(s) => visitor.visit_str(str::from_utf8(s).map_err(invalid_utf8)?),
        }
    }
}

impl<'de, R> de::Deserializer<'de> for &mut Deserializer<R>
where
    R: DeRead<'de>,
{
    type Error = Error;

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        self.parse_value(visitor)
    }

    fn deserialize_option<V>(self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        match self.peek()? {
            BSER_NULL => {
                self.discard();
                visitor.visit_none()
            }
            _ => visitor.visit_some(self),
        }
    }

    fn deserialize_newtype_struct<V>(self, _name: &str, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        visitor.visit_newtype_struct(self)
    }

    /// Parse an enum as an object like {key: value}, or a unit variant as just
    /// a value.
    fn deserialize_enum<V>(
        self,
        name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        match self.peek()? {
            BSER_BYTESTRING | BSER_UTF8STRING => {
                visitor.visit_enum(variant::UnitVariantAccess::new(self))
            }
            BSER_OBJECT => self.recurse(format_args!("object-like enum '{name}'"), |de| {
                de.discard();
                // For enum variants the object must have exactly one entry
                // (named the variant, but serde will perform that check).
                let nitems = de.next_count("enum object item count")?;
                if nitems != 1 {
                    return Err(de::Error::invalid_value(
                        de::Unexpected::Unsigned(nitems as u64),
                        &"integer `1`",
                    ));
                }
                visitor.visit_enum(variant::VariantAccess::new(de))
            }),
            ch => Err(Error::DeInvalidStartByte {
                kind: format!("enum '{name}'"),
                byte: ch,
            }),
        }
    }

    forward_to_deserialize_any! {
        bool i8 i16 i32 i64 u8 u16 u32 u64 f32 f64 char str string bytes
        byte_buf unit unit_struct seq tuple tuple_struct map struct identifier
        ignored_any
    }
}
