/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

pub mod args;
pub mod audit;
mod client;
pub mod config;
pub mod cookie_sync;
pub mod daemon;
pub mod debug_cmds;
pub mod delegate;
pub mod expr;
pub mod fields;
pub mod fs_detect;
pub mod logging;
mod named_pipe;
pub mod pdu;
pub mod persistence;
pub mod poison;
pub mod process_lock;
pub mod protocol;
pub mod query;
pub mod rage;
pub mod root;
pub mod saved_state;
pub mod scm;
pub mod session;
pub mod signals;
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
pub const BUILDINFO: &str = match option_env!("WATCHMAN_BUILDINFO") {
    Some(buildinfo) => buildinfo,
    None => concat!(env!("CARGO_PKG_VERSION"), "-dev"),
};

pub use client::{CanonicalPath, Client, ConnectionLost, Connector, Error, ResolvedRoot};
pub use client::{Subscription, SubscriptionData, Value};

/// `use watchman::prelude::*` for convenient access to the types
/// provided by this crate.
pub mod prelude {
    pub use crate::CanonicalPath;
    pub use crate::Client;
    pub use crate::Connector;
    pub use crate::ResolvedRoot;
    pub use crate::expr::*;
    pub use crate::fields::*;
    pub use crate::pdu::*;
    pub use crate::query_result_type;
}
