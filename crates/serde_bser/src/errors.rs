/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::fmt;

use serde::de;
use serde::ser;
use thiserror::Error;

use crate::opcode::header_byte_desc;

pub(crate) type Result<T> = ::std::result::Result<T, Error>;

#[derive(Error, Debug)]
pub enum Error {
    #[error("while deserializing BSER: invalid start byte for {}: {}", .kind, header_byte_desc(*.byte))]
    DeInvalidStartByte { kind: String, byte: u8 },

    #[error("error while deserializing BSER: {}", msg)]
    DeCustom { msg: String },

    #[error("while deserializing BSER: recursion limit exceeded with {}", .kind)]
    DeRecursionLimitExceeded { kind: String },

    #[error("while deserializing BSER: invalid {} length {}", .kind, .length)]
    DeInvalidLength { kind: String, length: i64 },

    #[error(
        "while deserializing BSER: {} length {} exceeds maximum {}",
        .kind,
        .length,
        .max
    )]
    DeLengthTooLarge {
        kind: String,
        length: usize,
        max: usize,
    },

    #[error("Expected {} bytes read, but only read {} bytes", .expected, .read)]
    DeEof { expected: usize, read: usize },

    #[error("Invalid magic header: {:?}", .magic)]
    DeInvalidMagic { magic: Vec<u8> },

    #[error("invalid UTF-8 in BSER string")]
    DeInvalidUtf8 {
        #[source]
        source: ::std::str::Utf8Error,
    },

    #[error("reader error while deserializing")]
    DeReader {
        #[source]
        source: ::std::io::Error,
    },

    #[error("error while serializing BSER: {}", .msg)]
    SerCustom { msg: String },

    #[error("while serializing BSER: need size of {}", .kind)]
    SerNeedSize { kind: &'static str },

    #[error("while serializing BSER: integer too big: {}", .v)]
    SerU64TooBig { v: u64 },

    #[error("IO Error")]
    Io(#[from] ::std::io::Error),
}

impl Error {
    pub(crate) fn de_reader_error(source: ::std::io::Error) -> Self {
        Self::DeReader { source }
    }
}

impl de::Error for Error {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        Error::DeCustom {
            msg: format!("{msg}"),
        }
    }
}

impl ser::Error for Error {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        Error::SerCustom {
            msg: format!("{msg}"),
        }
    }
}
