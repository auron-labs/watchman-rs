/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Rust client bindings for the Watchman filesystem watching service.

pub mod expr;
pub mod fields;
pub mod pdu;

/// `use watchman_client::prelude::*` for convenient access to the typed query
/// API provided by this crate.
pub mod prelude {
    pub use crate::expr::*;
    pub use crate::fields::*;
    pub use crate::pdu::*;
    pub use crate::query_result_type;
}
