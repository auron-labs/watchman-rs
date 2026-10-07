/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use core::ffi::c_void;
use std::io::Error as IoError;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::windows::named_pipe::NamedPipeClient;
use winapi::shared::winerror::{ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY};
use winapi::um::fileapi::{CreateFileW, OPEN_EXISTING};
use winapi::um::handleapi::INVALID_HANDLE_VALUE;
use winapi::um::namedpipeapi::WaitNamedPipeW;
use winapi::um::winbase::FILE_FLAG_OVERLAPPED;
use winapi::um::winnt::{GENERIC_READ, GENERIC_WRITE};

/// Total time to wait for a pipe instance to appear or become free.
const CONNECT_WAIT: std::time::Duration = std::time::Duration::from_secs(10);
/// Per-attempt `WaitNamedPipeW` budget.
const INSTANCE_WAIT_MS: u32 = 500;

use crate::Error;

/// An asynchronous connection to a Watchman Windows named pipe.
pub struct NamedPipe {
    io: NamedPipeClient,
}

impl NamedPipe {
    /// Connect to a Watchman server's named pipe.
    ///
    /// A single `CreateFileW` is not enough: the server creates the pipe
    /// asynchronously relative to client startup, and every instance can be
    /// busy while existing clients drain. Retry the not-found and busy
    /// errors, waiting for an instance like `WaitNamedPipe` does, for a
    /// bounded period before reporting failure.
    pub async fn connect(path: PathBuf) -> Result<Self, Error> {
        let win_path = path
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>();

        let deadline = std::time::Instant::now() + CONNECT_WAIT;
        let handle = loop {
            let handle = unsafe {
                // SAFETY: `win_path` is NUL-terminated and remains valid for this call.
                CreateFileW(
                    win_path.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    std::ptr::null_mut(),
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED,
                    std::ptr::null_mut(),
                )
            };
            if handle != INVALID_HANDLE_VALUE {
                break handle;
            }
            let error = IoError::last_os_error();
            let retryable = matches!(
                error.raw_os_error(),
                Some(code) if code == ERROR_FILE_NOT_FOUND as i32 || code == ERROR_PIPE_BUSY as i32
            );
            if !retryable || std::time::Instant::now() >= deadline {
                return Err(Error::Connect {
                    endpoint: path,
                    source: Box::new(error),
                });
            }
            unsafe {
                // SAFETY: `win_path` is NUL-terminated. This returns after at
                // most INSTANCE_WAIT_MS, whether or not an instance came free.
                WaitNamedPipeW(win_path.as_ptr(), INSTANCE_WAIT_MS);
            }
        };

        let io = unsafe {
            // SAFETY: `CreateFileW` returned a fresh owned handle. This is the only wrapper
            // created for it, and `NamedPipeClient::from_raw_handle` takes ownership even when
            // registering with Tokio fails; its temporary value then closes the handle. The
            // handle must not be closed or wrapped again after this call.
            NamedPipeClient::from_raw_handle(handle as *mut c_void).map_err(|err| {
                Error::Connect {
                    endpoint: path,
                    source: Box::new(err),
                }
            })?
        };
        Ok(Self { io })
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

/// Connect to a Watchman Windows named pipe.
pub(super) async fn connect(path: PathBuf) -> Result<NamedPipe, Error> {
    NamedPipe::connect(path).await
}
