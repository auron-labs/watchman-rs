/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

mod bunser;
mod map;
mod read;
mod seq;
mod template;
#[cfg(test)]
mod test;
mod variant;

use std::fmt;
use std::io;
use std::str;

use serde::de;
use serde::forward_to_deserialize_any;

use self::bunser::Bunser;
use self::bunser::PduInfo;
pub use self::read::DeRead;
pub use self::read::Reference;
pub use self::read::SliceRead;
use crate::errors::{Error, Result};
use crate::header::{
    BSER_ARRAY, BSER_BYTESTRING, BSER_FALSE, BSER_INT8, BSER_INT16, BSER_INT32, BSER_INT64,
    BSER_NULL, BSER_OBJECT, BSER_REAL, BSER_TEMPLATE, BSER_TRUE, BSER_UTF8STRING,
};

const MAX_DEPTH: usize = 128;

pub struct Deserializer<R> {
    bunser: Bunser<R>,
    pdu_info: PduInfo,
    remaining_depth: usize,
}

fn from_trait<'de, R, T>(read: R) -> Result<T>
where
    R: DeRead<'de>,
    T: de::Deserialize<'de>,
{
    let mut d = Deserializer::new(read)?;
    let value = de::Deserialize::deserialize(&mut d)?;
    d.end()?;
    Ok(value)
}

pub fn from_slice<'de, T>(slice: &'de [u8]) -> Result<T>
where
    T: de::Deserialize<'de>,
{
    from_trait(SliceRead::new(slice))
}

pub fn from_reader<R, T>(rdr: R) -> Result<T>
where
    R: io::Read,
    T: de::DeserializeOwned,
{
    from_trait(read::IoRead::new(rdr))
}

impl<'de, R> Deserializer<R>
where
    R: DeRead<'de>,
{
    pub fn new(read: R) -> Result<Self> {
        let (bunser, pdu_info) = Bunser::new(read)?;
        Ok(Deserializer {
            bunser,
            pdu_info,
            remaining_depth: MAX_DEPTH,
        })
    }

    /// Check that the value consumed the whole payload. Callers must invoke
    /// this after deserializing a value.
    pub fn end(&self) -> Result<()> {
        self.bunser.end()
    }

    #[inline]
    pub fn capabilities(&self) -> u32 {
        self.pdu_info.bser_capabilities
    }

    /// Return the BSER wire version used by the document.
    #[inline]
    pub fn version(&self) -> u8 {
        self.pdu_info.bser_version
    }

    /// Run `f` one nesting level deeper, failing once `MAX_DEPTH` is exceeded.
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
        match self.bunser.peek()? {
            BSER_ARRAY => self.recurse(format_args!("array"), |de| {
                de.bunser.discard();
                let nitems = de.check_count("array item count")?;
                visitor.visit_seq(seq::SeqAccess::new(de, nitems))
            }),
            BSER_OBJECT => self.recurse(format_args!("object"), |de| {
                de.bunser.discard();
                let nitems = de.check_count("object item count")?;
                visitor.visit_map(map::MapAccess::new(de, nitems))
            }),
            BSER_TRUE => self.visit_bool(visitor, true),
            BSER_FALSE => self.visit_bool(visitor, false),
            BSER_NULL => self.visit_unit(visitor),
            BSER_BYTESTRING => self.visit_bytestring(visitor),
            BSER_UTF8STRING => self.visit_utf8string(visitor),
            BSER_TEMPLATE => self.recurse(format_args!("template"), |de| {
                de.bunser.discard();

                let keys = de.template_keys()?;
                template::validate_keys(&keys)?;
                let nitems = de.check_count("template item count")?;
                de.bunser.check_template_expansion(keys.len(), nitems)?;
                visitor.visit_seq(template::Template::new(de, keys, nitems))
            }),
            BSER_REAL => visitor.visit_f64(self.bunser.next_f64()?),
            // The visitor is told the wire width, which serde's primitive
            // visitors and untagged-enum buffering both observe.
            opcode @ (BSER_INT8 | BSER_INT16 | BSER_INT32 | BSER_INT64) => {
                let value = self.bunser.check_next_int()?;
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

    fn template_keys(&mut self) -> Result<Vec<template::Key<'de>>> {
        // The list of keys is an ordinary BSER array.
        de::Deserialize::deserialize(self)
    }

    fn check_count(&mut self, kind: &str) -> Result<usize> {
        let count = self.bunser.check_next_int()?;
        self.bunser.check_count(kind, count)
    }

    fn visit_bytestring<V>(&mut self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        self.bunser.discard();
        let len = self.bunser.check_next_int()?;
        match self.bunser.read_bytes(len)? {
            Reference::Borrowed(s) => visitor.visit_borrowed_bytes(s),
            Reference::Copied(s) => visitor.visit_bytes(s),
        }
    }

    fn visit_utf8string<V>(&mut self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        self.bunser.discard();
        let len = self.bunser.check_next_int()?;
        let invalid_utf8 =
            |error| Error::de_reader_error(io::Error::new(io::ErrorKind::InvalidData, error));
        match self.bunser.read_bytes(len)? {
            Reference::Borrowed(s) => {
                visitor.visit_borrowed_str(str::from_utf8(s).map_err(invalid_utf8)?)
            }
            Reference::Copied(s) => visitor.visit_str(str::from_utf8(s).map_err(invalid_utf8)?),
        }
    }

    #[inline]
    fn visit_bool<V>(&mut self, visitor: V, value: bool) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        self.bunser.discard();
        visitor.visit_bool(value)
    }

    #[inline]
    fn visit_unit<V>(&mut self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        self.bunser.discard();
        visitor.visit_unit()
    }
}

impl<'de, R> de::Deserializer<'de> for &mut Deserializer<R>
where
    R: DeRead<'de>,
{
    type Error = Error;

    #[inline]
    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        self.parse_value(visitor)
    }

    #[inline]
    fn deserialize_option<V>(self, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        match self.bunser.peek()? {
            BSER_NULL => {
                self.bunser.discard();
                visitor.visit_none()
            }
            _ => visitor.visit_some(self),
        }
    }

    #[inline]
    fn deserialize_newtype_struct<V>(self, _name: &str, visitor: V) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        visitor.visit_newtype_struct(self)
    }

    /// Parse an enum as an object like {key: value}, or a unit variant as just
    /// a value.
    #[inline]
    fn deserialize_enum<V>(
        self,
        name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value>
    where
        V: de::Visitor<'de>,
    {
        match self.bunser.peek()? {
            BSER_BYTESTRING | BSER_UTF8STRING => {
                visitor.visit_enum(variant::UnitVariantAccess::new(self))
            }
            BSER_OBJECT => self.recurse(format_args!("object-like enum '{name}'"), |de| {
                de.bunser.discard();
                // For enum variants the object must have exactly one entry
                // (named the variant, but serde will perform that check).
                let nitems = de.check_count("enum object item count")?;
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
