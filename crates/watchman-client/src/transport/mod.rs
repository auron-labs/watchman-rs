/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;
#[cfg(unix)]
pub use unix::connect_unix_socket;

use std::io;
use std::path::Path;
use std::path::PathBuf;

use tokio::io::{AsyncRead, AsyncWrite};

use crate::Error;

/// A platform-native Watchman connection endpoint.
///
/// Watchman uses Unix domain sockets on Unix platforms and named pipes on
/// Windows.  This type lets callers choose an endpoint without making the
/// connection and discovery APIs platform-specific.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Endpoint {
    /// A Unix domain socket path.
    #[cfg(unix)]
    UnixSocket(PathBuf),

    /// A Windows named-pipe path.
    #[cfg(windows)]
    NamedPipe(PathBuf),
}

impl Endpoint {
    /// The endpoint kind native to this platform at `path`.
    pub fn from_path(path: impl Into<PathBuf>) -> Self {
        #[cfg(unix)]
        return Self::UnixSocket(path.into());
        #[cfg(windows)]
        return Self::NamedPipe(path.into());
    }

    pub fn path(&self) -> &Path {
        match self {
            #[cfg(unix)]
            Self::UnixSocket(path) => path,
            #[cfg(windows)]
            Self::NamedPipe(path) => path,
        }
    }
}

pub(crate) trait ReadWriteStream: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T> ReadWriteStream for T where T: AsyncRead + AsyncWrite + Unpin + Send {}

/// The stream type of a connection to a Watchman endpoint on this platform.
#[cfg(unix)]
pub type EndpointStream = tokio::net::UnixStream;
/// The stream type of a connection to a Watchman endpoint on this platform.
#[cfg(windows)]
pub type EndpointStream = tokio::net::windows::named_pipe::NamedPipeClient;

/// Connect to `endpoint`, keeping the OS error kind for callers that must
/// tell a missing listener from a refused one.
pub async fn connect_endpoint(endpoint: &Endpoint) -> io::Result<EndpointStream> {
    let path = endpoint.path().to_path_buf();
    #[cfg(unix)]
    return unix::connect(path).await;
    #[cfg(windows)]
    return windows::connect(path).await;
}

pub(crate) async fn connect(endpoint: Endpoint) -> Result<Box<dyn ReadWriteStream>, Error> {
    match connect_endpoint(&endpoint).await {
        Ok(stream) => Ok(Box::new(stream)),
        Err(source) => Err(Error::Connect {
            endpoint: endpoint.path().to_path_buf(),
            source: Box::new(source),
        }),
    }
}
