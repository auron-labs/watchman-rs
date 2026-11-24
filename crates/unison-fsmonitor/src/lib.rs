/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Unison's version 1 filesystem-monitor protocol.

pub mod backend;
mod event_queue;
#[cfg(test)]
mod fake_backend;
pub mod logging;
pub mod monitor;
mod notify_backend;
pub mod protocol;
mod registry;
pub mod runtime_backend;
pub mod watchman_backend;
