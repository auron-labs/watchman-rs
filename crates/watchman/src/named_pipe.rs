/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(windows)]
use core::ffi::c_void;
use std::io::Error as IoError;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;

use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::io::ReadBuf;
use tokio::net::windows::named_pipe::NamedPipeClient;
use winapi::shared::winerror::{ERROR_PIPE_CONNECTED, ERROR_PIPE_LISTENING};
use winapi::um::fileapi::CreateFileW;
use winapi::um::fileapi::OPEN_EXISTING;
use winapi::um::handleapi::INVALID_HANDLE_VALUE;
use winapi::um::namedpipeapi::{ConnectNamedPipe, CreateNamedPipeW, SetNamedPipeHandleState};
use winapi::um::winbase::FILE_FLAG_OVERLAPPED;
use winapi::um::winbase::{
    PIPE_ACCESS_DUPLEX, PIPE_NOWAIT, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES,
    PIPE_WAIT,
};
use winapi::um::winnt::GENERIC_READ;
use winapi::um::winnt::GENERIC_WRITE;

use crate::Error;
use crate::client::ReadWriteStream;

/// Wrapper around a tokio [`NamedPipeClient`]
pub struct NamedPipe {
    io: NamedPipeClient,
}

/// A server-side named-pipe instance which can be polled for a client connection.
pub(crate) struct NamedPipeServer {
    file: std::fs::File,
}

impl NamedPipeServer {
    pub(crate) fn create(path: &Path) -> Result<Self, IoError> {
        let path = path
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>();
        let handle = unsafe {
            // SAFETY: `path` is NUL-terminated and remains valid for this call. The returned
            // handle is transferred immediately to `File`, which closes it on drop.
            CreateNamedPipeW(
                path.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_NOWAIT,
                PIPE_UNLIMITED_INSTANCES,
                4096,
                4096,
                0,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(IoError::last_os_error());
        }
        let file = unsafe {
            // SAFETY: CreateNamedPipeW returned an owned, valid handle which has not been
            // wrapped elsewhere. `File` assumes ownership and will close it exactly once.
            std::fs::File::from_raw_handle(handle as _)
        };
        Ok(Self { file })
    }

    /// Returns true after a client has connected, false while this instance is still listening.
    pub(crate) fn poll_connect(&mut self) -> Result<bool, IoError> {
        let result = unsafe {
            // SAFETY: the handle belongs to `self.file` and is valid for the duration of the
            // call. No overlapped operation is requested because the pipe uses PIPE_NOWAIT.
            ConnectNamedPipe(self.file.as_raw_handle() as _, std::ptr::null_mut())
        };
        if result != 0 {
            return self.set_blocking_mode().map(|()| true);
        }

        match IoError::last_os_error().raw_os_error() {
            Some(code) if code == ERROR_PIPE_CONNECTED as i32 => {
                self.set_blocking_mode().map(|()| true)
            }
            Some(code) if code == ERROR_PIPE_LISTENING as i32 => Ok(false),
            _ => Err(IoError::last_os_error()),
        }
    }

    fn set_blocking_mode(&self) -> Result<(), IoError> {
        let mut mode = PIPE_READMODE_BYTE | PIPE_WAIT;
        let result = unsafe {
            // SAFETY: the handle belongs to `self.file`; `mode` is a valid writable DWORD for
            // the duration of the call, and the remaining optional outputs are null.
            SetNamedPipeHandleState(
                self.file.as_raw_handle() as _,
                &mut mode,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if result == 0 {
            return Err(IoError::last_os_error());
        }
        Ok(())
    }

    pub(crate) fn into_file(self) -> std::fs::File {
        self.file
    }
}

impl NamedPipe {
    pub async fn connect(path: PathBuf) -> Result<Self, Error> {
        let win_path = path
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>();

        let handle = unsafe {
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
        if handle == INVALID_HANDLE_VALUE {
            let err = IoError::last_os_error();
            return Err(Error::Connect {
                endpoint: path,
                source: Box::new(err),
            });
        }

        let io = unsafe {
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

impl ReadWriteStream for NamedPipe {}
