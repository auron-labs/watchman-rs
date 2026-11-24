/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Watchman-compatible daemon, diagnostics, and compatibility exports.
//!
//! The independent [`watchman_client`] crate owns the Rust client API. This
//! crate temporarily re-exports its client types, modules, prelude, and macro
//! so existing `watchman::...` imports continue to compile during migration.
//! New client applications should depend on `watchman-client` directly.

pub(crate) mod atomic_file;
pub mod cli;
pub mod config;
pub mod daemon;
mod daemon_diagnostics;
pub use watchman_client::expr;
pub use watchman_client::fields;
pub(crate) mod file_metadata;
pub(crate) mod logging;
#[cfg(windows)]
pub use watchman_client::named_pipe;
pub use watchman_client::pdu;
pub mod persistence;
pub(crate) mod poison;
pub mod protocol;
mod query;
pub mod root;
pub(crate) mod root_relative;
mod scm;
pub(crate) mod signals;
pub mod subscription;
pub(crate) mod sync;
pub mod trigger;
pub(crate) mod view;
pub mod watcher;
mod wire_codec;
pub mod wire_value;

pub const PACKAGE_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Watchman compatibility version reported on the wire for legacy client gates.
/// The CLI's `--version` and diagnostics report the Rust package version.
pub const PROTOCOL_VERSION: &str = "4.9.0";

pub use watchman_client::query_result_type;
pub use watchman_client::{
    CanonicalPath, Client, ConnectionLost, Connector, Endpoint, Error, ResolvedRoot, Subscription,
    SubscriptionData, Value,
};

pub mod prelude {
    pub use watchman_client::prelude::*;
}
