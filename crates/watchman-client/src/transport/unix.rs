/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tokio::net::UnixStream;

use crate::Error;

// Unix has no connectat(2), so a path that exceeds sun_path must be reached by
// its basename while the parent directory is the working directory. The lock
// keeps that window from overlapping another such connect; code outside this
// crate that uses relative paths still observes the changed directory.
static CONNECT_DIR_LOCK: Mutex<()> = Mutex::new(());

/// Connect a Unix domain stream socket.
///
/// Paths longer than `sun_path` (104 bytes on Darwin, 108 on Linux), such as
/// a macOS `TMPDIR` under `/var/folders`, are reached by basename from the
/// socket's parent directory.
pub fn connect_unix_socket(path: &Path) -> io::Result<StdUnixStream> {
    match StdUnixStream::connect(path) {
        // std reports an over-long path as InvalidInput.
        Err(error) if error.kind() == io::ErrorKind::InvalidInput => connect_by_basename(path),
        result => result,
    }
}

fn connect_by_basename(path: &Path) -> io::Result<StdUnixStream> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("socket path {} has no parent directory", path.display()),
        )
    })?;
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("socket path {} has no file name", path.display()),
        )
    })?;

    let _guard = CONNECT_DIR_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let directory = std::fs::File::open(parent)?;
    let current_directory = std::fs::File::open(".")?;
    nix::unistd::fchdir(&directory)?;
    let result = StdUnixStream::connect(Path::new(name));
    nix::unistd::fchdir(&current_directory)?;
    result
}

#[expect(
    clippy::unused_async,
    reason = "keeps the signature shared with the async Windows transport"
)]
pub(super) async fn connect(path: PathBuf) -> Result<UnixStream, Error> {
    let stream = connect_unix_socket(&path).map_err(Error::ConnectionError)?;
    stream
        .set_nonblocking(true)
        .map_err(Error::ConnectionError)?;
    UnixStream::from_std(stream).map_err(Error::ConnectionError)
}
