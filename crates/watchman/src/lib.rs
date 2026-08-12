/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Rust client bindings and daemon support for a Watchman-compatible server.
//!
//! `watchman::prelude::*` re-exports the most common client-facing types,
//! including the query expression builders, typed query result fields, and the
//! `query_result_type!` helper macro.
//!
//! Query expressions cover both the original case-sensitive operators and the
//! case-insensitive wrappers:
//! `Expr::DirName`/`Expr::IDirName`,
//! `Expr::Match`/`Expr::IMatch`,
//! `Expr::Name`/`Expr::IName`, and
//! `Expr::Pcre`/`Expr::IPcre`.
//!
//! Query result structs should use the provided field wrappers rather than
//! manually deserializing raw Watchman field names. That includes the integer
//! timestamp wrappers for access, modified, and change times such as
//! `ATimeField`, `ATimeInMillisecondsField`, `ATimeInMicrosecondsField`,
//! `ATimeInNanosecondsField`, `MTimeInMillisecondsField`,
//! `MTimeInMicrosecondsField`, `MTimeInNanosecondsField`,
//! `CTimeInMillisecondsField`, `CTimeInMicrosecondsField`, and
//! `CTimeInNanosecondsField`.
//!
//! ```
//! use serde::Deserialize;
//! use watchman::prelude::*;
//!
//! query_result_type! {
//!     struct FileTimes {
//!         name: NameField,
//!         atime: ATimeField,
//!         atime_ms: ATimeInMillisecondsField,
//!         mtime_ns: MTimeInNanosecondsField,
//!         ctime_us: CTimeInMicrosecondsField,
//!     }
//! }
//!
//! let expr = Expr::All(vec![
//!     Expr::IDirName(DirNameTerm {
//!         path: "src".into(),
//!         depth: None,
//!     }),
//!     Expr::IMatch(MatchTerm {
//!         glob: "**/*.rs".into(),
//!         wholename: true,
//!         include_dot_files: false,
//!         no_escape: false,
//!     }),
//! ]);
//!
//! let _ = std::any::type_name::<FileTimes>();
//! let _ = expr;
//! ```

pub mod args;
pub mod audit;
mod client;
pub mod config;
pub mod cookie_sync;
pub mod daemon;
pub mod debug_cmds;
pub mod delegate;
pub mod diag;
pub use watchman_client::expr;
pub use watchman_client::fields;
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
pub const BUILDINFO: &str = match option_env!("WATCHMAN_BUILDINFO") {
    Some(buildinfo) => buildinfo,
    None => concat!(env!("CARGO_PKG_VERSION"), "-dev"),
};

pub use client::{CanonicalPath, Client, ConnectionLost, Connector, Error, ResolvedRoot};
pub use client::{Subscription, SubscriptionData, Value};
pub use watchman_client::query_result_type;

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
