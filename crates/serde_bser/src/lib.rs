/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg_attr(fbcode_build, deny(warnings, rust_2018_idioms))]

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
pub use crate::ser::SerializerOptions;
pub use crate::ser::serialize;
pub use crate::ser::serialize_v1;
pub use crate::ser::serialize_with_options;
