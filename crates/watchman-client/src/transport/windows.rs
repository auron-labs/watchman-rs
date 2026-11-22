/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io::Error as IoError;
use std::path::PathBuf;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
use winapi::shared::winerror::{ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY};

use crate::Error;

/// Total time to wait for a pipe instance to appear or become free.
const CONNECT_WAIT: Duration = Duration::from_secs(10);
/// Pause between attempts while the pipe is missing or every instance is busy.
const RETRY_INTERVAL: Duration = Duration::from_millis(50);

pub struct NamedPipe {
    io: NamedPipeClient,
}

impl NamedPipe {
    /// Connect to a Watchman server's named pipe.
    ///
    /// A single open is not enough: the server creates the pipe
    /// asynchronously relative to client startup, and every instance can be
    /// busy while existing clients drain. Retry the not-found and busy
    /// errors for a bounded period before reporting failure.
    pub async fn connect(path: PathBuf) -> Result<Self, Error> {
        let deadline = Instant::now() + CONNECT_WAIT;
        loop {
            let error = match ClientOptions::new().open(&path) {
                Ok(io) => return Ok(Self { io }),
                Err(error) => error,
            };
            let retryable = error
                .raw_os_error()
                .and_then(|code| u32::try_from(code).ok())
                .is_some_and(|code| matches!(code, ERROR_FILE_NOT_FOUND | ERROR_PIPE_BUSY));
            if !retryable || Instant::now() >= deadline {
                return Err(Error::Connect {
                    endpoint: path,
                    source: Box::new(error),
                });
            }
            tokio::time::sleep(RETRY_INTERVAL).await;
        }
    }
}

impl AsyncRead for NamedPipe {
    fn poll_read(
        self: Pin<&mut Self>,
        ctx: &mut Context,
        buf: &mut ReadBuf,
    ) -> Poll<Result<(), IoError>> {
        AsyncRead::poll_read(Pin::new(&mut self.get_mut().io), ctx, buf)
    }
}

impl AsyncWrite for NamedPipe {
    fn poll_write(
        self: Pin<&mut Self>,
        ctx: &mut Context,
        buf: &[u8],
    ) -> Poll<Result<usize, IoError>> {
        AsyncWrite::poll_write(Pin::new(&mut self.get_mut().io), ctx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, ctx: &mut Context) -> Poll<Result<(), IoError>> {
        AsyncWrite::poll_flush(Pin::new(&mut self.get_mut().io), ctx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, ctx: &mut Context) -> Poll<Result<(), IoError>> {
        AsyncWrite::poll_shutdown(Pin::new(&mut self.get_mut().io), ctx)
    }
}

pub(super) async fn connect(path: PathBuf) -> Result<NamedPipe, Error> {
    NamedPipe::connect(path).await
}
