/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::path::PathBuf;

use tokio::net::UnixStream;

use crate::Error;

/// Connect to a Watchman Unix domain socket.
pub(super) async fn connect(path: PathBuf) -> Result<UnixStream, Error> {
    UnixStream::connect(path)
        .await
        .map_err(Error::ConnectionError)
}
