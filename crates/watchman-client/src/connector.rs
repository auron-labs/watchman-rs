/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use serde_bser::frame::Limits;
use std::path::Path;
use std::path::PathBuf;

use tokio::process::Command;

use crate::client::Client;
use crate::error::Error;
use crate::pdu::GetSockNameResponse;
use crate::transport;
use crate::transport::Endpoint;

#[derive(Clone)]
pub struct Connector {
    watchman_cli_path: Option<PathBuf>,
    endpoint: Option<Endpoint>,
}

impl Default for Connector {
    fn default() -> Self {
        Self::new()
    }
}

impl Connector {
    pub fn new() -> Self {
        Self {
            watchman_cli_path: None,
            // The environment at construction time is the one a Connector
            // observes, for compatibility with the existing builder.
            endpoint: std::env::var_os("WATCHMAN_SOCK").map(Endpoint::from_path),
        }
    }

    #[must_use]
    pub fn watchman_cli_path<P: AsRef<Path>>(mut self, path: P) -> Self {
        self.watchman_cli_path = Some(path.as_ref().to_path_buf());
        self
    }

    /// Use this endpoint instead of environment or command-line discovery.
    #[must_use]
    pub fn endpoint(mut self, endpoint: Endpoint) -> Self {
        self.endpoint = Some(endpoint);
        self
    }

    #[cfg(unix)]
    #[must_use]
    pub fn unix_domain_socket<P: AsRef<Path>>(self, path: P) -> Self {
        self.endpoint(Endpoint::UnixSocket(path.as_ref().to_path_buf()))
    }

    #[cfg(windows)]
    #[must_use]
    pub fn named_pipe_path<P: AsRef<Path>>(self, path: P) -> Self {
        self.endpoint(Endpoint::NamedPipe(path.as_ref().to_path_buf()))
    }

    /// Resolve the endpoint used to connect to Watchman.
    ///
    /// Resolution prefers a configured endpoint, then the `WATCHMAN_SOCK`
    /// value captured by [`Connector::new`], an explicitly configured
    /// Watchman executable, and finally `watchman` found through `PATH`.
    pub async fn resolve_endpoint(&self) -> Result<Endpoint, Error> {
        if let Some(endpoint) = &self.endpoint {
            return Ok(endpoint.clone());
        }

        let watchman_path = self
            .watchman_cli_path
            .as_deref()
            .unwrap_or_else(|| Path::new("watchman"));

        let mut cmd = Command::new(watchman_path);
        cmd.args(["--output-encoding", "bser-v2", "get-sockname"]);

        #[cfg(windows)]
        cmd.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);

        let output = cmd
            .output()
            .await
            .map_err(|source| Error::ConnectionDiscovery {
                watchman_path: watchman_path.to_path_buf(),
                reason: format!("could not start Watchman CLI ({})", source.kind()),
                status: None,
                stderr: String::new(),
            })?;

        if !output.status.success() {
            return Err(Error::ConnectionDiscovery {
                watchman_path: watchman_path.to_path_buf(),
                reason: "watchman get-sockname exited unsuccessfully".to_string(),
                status: Some(output.status),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            });
        }

        let info =
            parse_discovery_response(&output.stdout).ok_or_else(|| Error::ConnectionDiscovery {
                watchman_path: watchman_path.to_path_buf(),
                reason: "watchman get-sockname emitted invalid protocol output".to_string(),
                status: Some(output.status),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            })?;

        if let Some(message) = info.error {
            return Err(Error::WatchmanServerError {
                message,
                command: "get-sockname".into(),
            });
        }

        match info.unix_domain.as_ref().or(info.sockname.as_ref()) {
            Some(path) => Ok(Endpoint::from_path(path)),
            None => Err(Error::MissingField {
                fieldname: "sockname",
                command: "get-sockname".into(),
                response: format!("{info:#?}"),
            }),
        }
    }

    pub async fn connect(&self) -> Result<Client, Error> {
        let endpoint = self.resolve_endpoint().await?;
        let stream = transport::connect(endpoint).await?;
        let (client, mut task) = Client::with_stream(stream);
        tokio::spawn(async move { task.run().await });

        Ok(client)
    }
}

/// Discovery commands write a single BSER response to stdout. Treat all other
/// stdout bytes as a protocol violation: accepting a valid frame surrounded by
/// diagnostics would make endpoint discovery depend on incidental CLI output.
fn parse_discovery_response(stdout: &[u8]) -> Option<GetSockNameResponse> {
    let (response, header) = serde_bser::from_slice_with_limits(stdout, Limits::RESPONSE).ok()?;
    (header.total_len == stdout.len()).then_some(response)
}
