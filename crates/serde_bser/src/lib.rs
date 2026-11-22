/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

pub mod bytestring;
pub mod de;
mod errors;
pub mod frame;
mod header;
pub mod ser;
pub mod value;

pub use crate::de::from_reader;
pub use crate::de::from_slice;
pub use crate::errors::Error;
pub use crate::header::{
    BSER_ARRAY, BSER_BYTESTRING, BSER_CAP_DISABLE_UNICODE, BSER_FALSE, BSER_INT8, BSER_INT16,
    BSER_INT32, BSER_INT64, BSER_MAGIC, BSER_NULL, BSER_OBJECT, BSER_REAL, BSER_TEMPLATE,
    BSER_TRUE, BSER_UTF8STRING, BSER_VERSION_1, BSER_VERSION_2,
};
pub use crate::ser::SerializerOptions;
pub use crate::ser::serialize;
pub use crate::ser::serialize_v1;
pub use crate::ser::serialize_with_options;
