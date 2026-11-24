/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

pub mod bytestring;
#[cfg(test)]
mod codec_test;
mod de;
mod errors;
pub mod frame;
mod opcode;
mod ser;
pub mod value;

pub use crate::de::from_reader;
pub use crate::de::from_slice;
pub use crate::de::from_slice_with_header;
pub use crate::de::from_slice_with_limits;
pub use crate::errors::Error;
pub use crate::opcode::{
    BSER_ARRAY, BSER_BYTESTRING, BSER_CAP_DISABLE_UNICODE, BSER_CAP_DISABLE_UNICODE_FOR_ERRORS,
    BSER_FALSE, BSER_INT8, BSER_INT16, BSER_INT32, BSER_INT64, BSER_MAGIC, BSER_NULL, BSER_OBJECT,
    BSER_REAL, BSER_TEMPLATE, BSER_TRUE, BSER_UTF8STRING, BSER_VERSION_1, BSER_VERSION_2,
};
pub use crate::ser::SerializerOptions;
pub use crate::ser::serialize;
pub use crate::ser::serialize_v1;
pub use crate::ser::serialize_with_options;
