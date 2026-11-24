/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::path::PathBuf;
use std::process::ExitStatus;

use thiserror::Error;

#[derive(Error)]
pub enum ConnectionLost {
    #[error("Client task exited")]
    ClientTaskExited,

    #[error("Client task failed")]
    Error(String),
}

impl std::fmt::Debug for ConnectionLost {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ClientTaskExited => formatter.write_str("ClientTaskExited"),
            Self::Error(_) => formatter.write_str("ClientTaskFailed"),
        }
    }
}

#[derive(Error)]
pub enum Error {
    #[error("Lost connection to watchman")]
    ConnectionLost(#[from] ConnectionLost),

    #[error("Watchman connection discovery failed")]
    ConnectionDiscovery {
        /// The executable used for discovery. This remains available to callers
        /// for targeted diagnostics, but is intentionally not rendered by this
        /// error's `Display` or `Debug` implementations.
        watchman_path: PathBuf,
        /// A stable, payload-free summary of the failure.
        reason: String,
        /// The command's exit status, when the command was successfully
        /// started. A spawn failure has no exit status.
        status: Option<ExitStatus>,
        /// The command's stderr, retained for callers that need diagnostics.
        /// It is intentionally not rendered by this error's `Display` or
        /// `Debug` implementations.
        stderr: String,
    },
    #[error("The Watchman server reported an error")]
    WatchmanServerError { message: String, command: String },
    #[error("The Watchman server did not return `{fieldname}`")]
    MissingField {
        fieldname: &'static str,
        command: String,
        response: String,
    },

    #[error("Failed to deserialize a Watchman response")]
    Deserialize {
        data: Vec<u8>,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },

    #[error("Serialization error")]
    Serialize {
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },

    #[error("Failed to connect to Watchman")]
    Connect {
        endpoint: PathBuf,
        #[source]
        source: Box<std::io::Error>,
    },
}

impl std::fmt::Debug for Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Errors often hold protocol bytes, server messages, or a path copied
        // from the environment. Keep those values available as typed fields,
        // but do not leak them through routine diagnostics.
        match self {
            Self::ConnectionLost(error) => formatter
                .debug_tuple("ConnectionLost")
                .field(error)
                .finish(),
            Self::ConnectionDiscovery { status, .. } => formatter
                .debug_struct("ConnectionDiscovery")
                .field("status", status)
                .finish(),
            Self::WatchmanServerError { .. } => formatter.write_str("WatchmanServerError"),
            Self::MissingField { .. } => formatter.write_str("MissingField"),
            Self::Deserialize { .. } => formatter.write_str("Deserialize"),
            Self::Serialize { .. } => formatter.write_str("Serialize"),
            Self::Connect { .. } => formatter.write_str("Connect"),
        }
    }
}

/// Why the connection task stopped. The text reaches callers through
/// [`ConnectionLost::Error`].
#[derive(Debug, Error)]
pub(crate) enum TaskError {
    #[error("I/O error while communicating with Watchman")]
    Io(#[from] std::io::Error),

    #[error("Task is shutting down")]
    Shutdown,

    #[error("EOF on Watchman socket")]
    Eof,

    #[error("Failed to deserialize a Watchman response")]
    Deserialize,
}
