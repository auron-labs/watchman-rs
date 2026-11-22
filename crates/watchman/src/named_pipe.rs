/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io::Error as IoError;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::Path;

pub use watchman_client::named_pipe::NamedPipe;
use winapi::shared::winerror::{ERROR_PIPE_CONNECTED, ERROR_PIPE_LISTENING};
use winapi::um::handleapi::INVALID_HANDLE_VALUE;
use winapi::um::namedpipeapi::{ConnectNamedPipe, CreateNamedPipeW, SetNamedPipeHandleState};
use winapi::um::winbase::{
    PIPE_ACCESS_DUPLEX, PIPE_NOWAIT, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES,
    PIPE_WAIT,
};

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
            std::fs::File::from_raw_handle(handle.cast())
        };
        Ok(Self { file })
    }

    /// Returns true after a client has connected, false while this instance is still listening.
    pub(crate) fn poll_connect(&mut self) -> Result<bool, IoError> {
        let result = unsafe {
            // SAFETY: the handle belongs to `self.file` and is valid for the duration of the
            // call. No overlapped operation is requested because the pipe uses PIPE_NOWAIT.
            ConnectNamedPipe(self.file.as_raw_handle().cast(), std::ptr::null_mut())
        };
        if result != 0 {
            return self.set_blocking_mode().map(|()| true);
        }

        let error = IoError::last_os_error();
        match error
            .raw_os_error()
            .and_then(|code| u32::try_from(code).ok())
        {
            Some(ERROR_PIPE_CONNECTED) => self.set_blocking_mode().map(|()| true),
            Some(ERROR_PIPE_LISTENING) => Ok(false),
            _ => Err(error),
        }
    }

    fn set_blocking_mode(&self) -> Result<(), IoError> {
        let mut mode = PIPE_READMODE_BYTE | PIPE_WAIT;
        let result = unsafe {
            // SAFETY: the handle belongs to `self.file`; `mode` is a valid writable DWORD for
            // the duration of the call, and the remaining optional outputs are null.
            SetNamedPipeHandleState(
                self.file.as_raw_handle().cast(),
                &raw mut mode,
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
