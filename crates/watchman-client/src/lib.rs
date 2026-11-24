/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Rust client bindings for the Watchman filesystem watching service.
//!
//! Start with [`Connector`] and import [`prelude`] for typed query expressions,
//! result fields, protocol data units, and [`query_result_type!`]. The client
//! connects over Unix domain sockets on Unix and named pipes on Windows.
//!
//! ```
//! use watchman_client::prelude::*;
//!
//! query_result_type! {
//!     struct FileTimes {
//!         name: NameField,
//!         mtime_ns: MTimeInNanosecondsField,
//!     }
//! }
//!
//! let expression = Expr::IMatch(MatchTerm {
//!     glob: "**/*.rs".into(),
//!     wholename: true,
//!     include_dot_files: false,
//!     no_escape: false,
//! });
//!
//! let _ = std::any::type_name::<FileTimes>();
//! let _ = expression;
//! ```

mod client;
mod connector;
mod error;
mod task;
mod transport;

#[cfg(windows)]
pub mod named_pipe {
    pub use crate::transport::EndpointStream as NamedPipe;
}

pub mod expr;
pub mod fields;
pub mod pdu;

pub use client::{CanonicalPath, Client, ResolvedRoot, Subscription, SubscriptionData, Value};
pub use connector::Connector;
pub use error::{ConnectionLost, Error};
pub use transport::{Endpoint, EndpointStream, connect_endpoint};

#[cfg(unix)]
pub use transport::connect_unix_socket;

/// `use watchman_client::prelude::*` for convenient access to the typed query
/// API provided by this crate.
pub mod prelude {
    pub use crate::expr::*;
    pub use crate::fields::*;
    pub use crate::pdu::*;
    pub use crate::query_result_type;
    pub use crate::{CanonicalPath, Client, Connector, Endpoint, ResolvedRoot};
}
