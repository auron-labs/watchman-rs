/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::path::PathBuf;

use crate::Error;
use crate::named_pipe::NamedPipe;

/// Connect to a Watchman Windows named pipe.
///
/// Named-pipe ownership remains in the existing transport implementation
/// until the Windows-specific hardening work is completed.
pub(super) async fn connect(path: PathBuf) -> Result<NamedPipe, Error> {
    NamedPipe::connect(path).await
}
