/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use tokio::net::UnixStream;

use crate::Error;

// Unix has no connectat(2), so a path that exceeds sun_path must be reached by
// its basename while the parent directory is the working directory — the same
// workaround the daemon uses when binding. The lock keeps the process working
// directory stable while another thread performs a relative connect.
static CONNECT_DIR_LOCK: Mutex<()> = Mutex::new(());

/// Capacity of `sockaddr_un.sun_path` on this platform (104 on Darwin, 108 on
/// Linux).
fn sun_path_capacity() -> usize {
    unsafe { std::mem::zeroed::<libc::sockaddr_un>().sun_path.len() }
}

/// Connect a Unix domain stream socket.
///
/// Paths that fit `sun_path` connect directly. Longer paths are connected to
/// by basename while the socket's parent directory is temporarily the process
/// working directory, so deep runtime directories (for example a macOS
/// `TMPDIR` under `/var/folders`) do not fail with `path must be shorter than
/// SUN_LEN`.
pub fn connect_unix_socket(path: &Path) -> io::Result<StdUnixStream> {
    if path.as_os_str().len() < sun_path_capacity() {
        return StdUnixStream::connect(path);
    }

    let _guard = CONNECT_DIR_LOCK
        .lock()
        .expect("connect directory lock poisoned");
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
    let directory = std::fs::File::open(parent)?;
    let current_directory = std::fs::File::open(".")?;
    if unsafe { libc::fchdir(directory.as_raw_fd()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    let result = StdUnixStream::connect(Path::new(name));
    if unsafe { libc::fchdir(current_directory.as_raw_fd()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    result
}

/// Connect to a Watchman Unix domain socket.
pub(super) async fn connect(path: PathBuf) -> Result<UnixStream, Error> {
    let stream = connect_unix_socket(&path).map_err(Error::ConnectionError)?;
    stream
        .set_nonblocking(true)
        .map_err(Error::ConnectionError)?;
    UnixStream::from_std(stream).map_err(Error::ConnectionError)
}
