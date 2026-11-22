/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Unison's version 1 filesystem-monitor protocol.
//!
//! The binary owns stdin/stdout; this library keeps parsing, path handling,
//! registry ownership, and monitor state independently testable.

pub mod backend;
pub mod config;
mod event_queue;
#[cfg(test)]
mod fake_backend;
pub mod logging;
pub mod monitor;
pub mod notify_backend;
pub mod path_codec;
pub mod protocol;
pub mod registry;
pub mod runtime_backend;
pub mod watchman_backend;

pub use backend::{
    Backend, BackendEvent, BackendLimits, BackendWatch, TaggedBackendEvent, WatchRequest,
};
pub use config::{BackendMode, Config};
pub use monitor::Monitor;
pub use protocol::{Command, ProtocolError, Response};
