/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Platform-native transports for the private client connection task.

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;
#[cfg(unix)]
pub use unix::connect_unix_socket;
#[cfg(windows)]
pub use windows::NamedPipe;

use tokio::io::{AsyncRead, AsyncWrite};

use crate::{Endpoint, Error};

/// A stream usable by the Watchman client task.
///
/// This remains crate-private so the public client API is independent of the
/// platform-specific connection implementation.
pub(crate) trait ReadWriteStream: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T> ReadWriteStream for T where T: AsyncRead + AsyncWrite + Unpin + Send {}

/// Establish a stream for a platform-native Watchman endpoint.
pub(crate) async fn connect(endpoint: Endpoint) -> Result<Box<dyn ReadWriteStream>, Error> {
    #[cfg(unix)]
    let stream = match endpoint {
        Endpoint::UnixSocket(path) => unix::connect(path).await?,
    };

    #[cfg(windows)]
    let stream = match endpoint {
        Endpoint::NamedPipe(path) => windows::connect(path).await?,
    };

    Ok(Box::new(stream))
}
