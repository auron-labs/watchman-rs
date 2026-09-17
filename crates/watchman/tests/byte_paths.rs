/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Filesystem capability probe for path components that are not valid UTF-8.
//!
//! Linux filesystems store path names as arbitrary bytes, so tests can create
//! names such as `bad\xff`. APFS on macOS rejects those names with `EILSEQ`
//! before any product code runs. Tests that intrinsically need byte-path
//! fixtures call [`supported`] and skip when the filesystem cannot host them.

#![allow(dead_code)]

/// Reports whether the filesystem holding `dir` can represent path components
/// whose bytes are not valid UTF-8.
///
/// The probe creates and removes a short non-UTF-8 directory name inside `dir`,
/// which must already exist. It returns `false` only for the precise `EILSEQ`
/// refusal; any other error is a genuine fixture failure and panics rather than
/// being mistaken for an unsupported platform.
#[cfg(unix)]
pub fn supported(dir: &std::path::Path) -> bool {
    use std::os::unix::ffi::OsStrExt;

    let probe = dir.join(std::ffi::OsStr::from_bytes(b".watchman-byte-probe\xff"));
    match std::fs::create_dir(&probe) {
        Ok(()) => {
            let _ = std::fs::remove_dir(&probe);
            true
        }
        Err(err) if err.raw_os_error() == Some(libc::EILSEQ) => false,
        Err(err) => panic!("non-UTF-8 path capability probe failed: {err}"),
    }
}
