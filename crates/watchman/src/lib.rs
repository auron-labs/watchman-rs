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

pub mod args;
pub mod audit;
pub mod config;
pub mod cookie_sync;
pub mod daemon;
mod daemon_diagnostics;
pub mod debug_cmds;
#[cfg(unix)]
pub mod delegate;
pub mod diag;
pub use watchman_client::expr;
pub use watchman_client::fields;
pub mod file_metadata;
pub mod fs_detect;
pub mod logging;
#[cfg(windows)]
pub mod named_pipe;
#[cfg(not(windows))]
mod named_pipe;
pub use watchman_client::pdu;
pub mod persistence;
pub mod poison;
pub mod process_lock;
pub mod protocol;
pub mod protocol_value;
pub mod query;
pub mod rage;
pub mod root;
pub mod saved_state;
pub mod scm;
pub mod session;
pub mod signals;
#[cfg(unix)]
pub mod socket_perms;
pub mod state;
pub mod subscription;
#[doc(hidden)]
pub mod test_support;
pub mod trigger;
pub mod view;
pub mod watcher;
pub mod watcher_fsevents;
pub mod watcher_linux;

pub(crate) const PACKAGE_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Watchman compatibility version reported on the wire for legacy client gates.
/// The CLI's `--version` and diagnostics report the Rust package version.
pub const PROTOCOL_VERSION: &str = "4.9.0";
pub const BUILDINFO: &str = match option_env!("WATCHMAN_BUILDINFO") {
    Some(buildinfo) => buildinfo,
    None => concat!(env!("CARGO_PKG_VERSION"), "-dev"),
};

pub use watchman_client::query_result_type;
pub use watchman_client::{
    CanonicalPath, Client, ConnectionLost, Connector, Endpoint, Error, ResolvedRoot, Subscription,
    SubscriptionData, Value,
};

/// `use watchman::prelude::*` for convenient access to the types
/// provided by this crate.
pub mod prelude {
    pub use watchman_client::prelude::*;
}
