/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY};

const CONNECT_WAIT: Duration = Duration::from_secs(10);
const RETRY_INTERVAL: Duration = Duration::from_millis(50);

/// Connect to a Watchman server's named pipe.
///
/// A single open is not enough: the server creates the pipe asynchronously
/// relative to client startup, and every instance can be busy while existing
/// clients drain. Retry the not-found and busy errors for a bounded period
/// before reporting failure.
pub(super) async fn connect(path: PathBuf) -> io::Result<NamedPipeClient> {
    let deadline = Instant::now() + CONNECT_WAIT;
    loop {
        let error = match ClientOptions::new().open(&path) {
            Ok(io) => return Ok(io),
            Err(error) => error,
        };
        let retryable = error
            .raw_os_error()
            .and_then(|code| u32::try_from(code).ok())
            .is_some_and(|code| matches!(code, ERROR_FILE_NOT_FOUND | ERROR_PIPE_BUSY));
        if !retryable || Instant::now() >= deadline {
            return Err(error);
        }
        tokio::time::sleep(RETRY_INTERVAL).await;
    }
}
