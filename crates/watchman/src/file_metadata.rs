/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Platform-portable accessors for `std::fs::Metadata`/`std::fs::FileType`
//! fields that only exist behind `std::os::unix::fs` extension traits.
//!
//! Method names match `std::os::unix::fs::MetadataExt` so query, view, and
//! root code paths stay identical across platforms. On Unix every method
//! forwards to `MetadataExt`/`FileTypeExt`. On Windows the values come from
//! `std::os::windows::fs::MetadataExt` where an equivalent exists:
//!
//! - `dev`/`ino` report `0` and `nlink` reports `1`: the volume serial
//!   number, file index, and link count are only available from an open
//!   handle, which `Metadata` does not expose on stable Rust.
//! - `mtime`/`atime` map to last-write/last-access time; `ctime` maps to
//!   creation time (NTFS birth time), the closest Windows counterpart of the
//!   Unix inode change time.
//! - `uid`/`gid` have no local-user meaning on Windows and return `0`.
//! - `mode` is synthesized as Unix-style file-type bits plus permission bits:
//!   read-only files report `0o444`, writable files `0o666`, directories
//!   additionally get `0o111`, symlinks report `0o777`.
//! - The device/fifo/socket file-type predicates are always `false`: none of
//!   those node types exist on Windows filesystems.

pub trait PlatformMetadataExt {
    fn mode(&self) -> u32;
    fn uid(&self) -> u32;
    fn gid(&self) -> u32;
    fn ino(&self) -> u64;
    fn dev(&self) -> u64;
    fn nlink(&self) -> u64;
    fn atime(&self) -> i64;
    fn atime_nsec(&self) -> i64;
    fn mtime(&self) -> i64;
    fn mtime_nsec(&self) -> i64;
    fn ctime(&self) -> i64;
    fn ctime_nsec(&self) -> i64;
}

pub trait PlatformFileTypeExt {
    fn is_block_device(&self) -> bool;
    fn is_char_device(&self) -> bool;
    fn is_fifo(&self) -> bool;
    fn is_socket(&self) -> bool;
}

#[cfg(unix)]
mod imp {
    use super::{PlatformFileTypeExt, PlatformMetadataExt};
    use std::fs::{FileType, Metadata};
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    impl PlatformMetadataExt for Metadata {
        fn mode(&self) -> u32 {
            MetadataExt::mode(self)
        }
        fn uid(&self) -> u32 {
            MetadataExt::uid(self)
        }
        fn gid(&self) -> u32 {
            MetadataExt::gid(self)
        }
        fn ino(&self) -> u64 {
            MetadataExt::ino(self)
        }
        fn dev(&self) -> u64 {
            MetadataExt::dev(self)
        }
        fn nlink(&self) -> u64 {
            MetadataExt::nlink(self)
        }
        fn atime(&self) -> i64 {
            MetadataExt::atime(self)
        }
        fn atime_nsec(&self) -> i64 {
            MetadataExt::atime_nsec(self)
        }
        fn mtime(&self) -> i64 {
            MetadataExt::mtime(self)
        }
        fn mtime_nsec(&self) -> i64 {
            MetadataExt::mtime_nsec(self)
        }
        fn ctime(&self) -> i64 {
            MetadataExt::ctime(self)
        }
        fn ctime_nsec(&self) -> i64 {
            MetadataExt::ctime_nsec(self)
        }
    }

    impl PlatformFileTypeExt for FileType {
        fn is_block_device(&self) -> bool {
            FileTypeExt::is_block_device(self)
        }
        fn is_char_device(&self) -> bool {
            FileTypeExt::is_char_device(self)
        }
        fn is_fifo(&self) -> bool {
            FileTypeExt::is_fifo(self)
        }
        fn is_socket(&self) -> bool {
            FileTypeExt::is_socket(self)
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::{PlatformFileTypeExt, PlatformMetadataExt};
    use std::fs::{FileType, Metadata};
    use std::os::windows::fs::MetadataExt;

    // FILE_ATTRIBUTE_READONLY / FILE_ATTRIBUTE_DIRECTORY from the Windows SDK.
    const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;

    // Windows file times are 100ns ticks since 1601-01-01 UTC.
    const TICKS_PER_SECOND: u64 = 10_000_000;
    const TICK_TO_UNIX_EPOCH_SECONDS: u64 = 11_644_473_600;
    const NANOS_PER_TICK: u64 = 100;

    fn ticks_to_unix_seconds(ticks: u64) -> i64 {
        (ticks / TICKS_PER_SECOND).saturating_sub(TICK_TO_UNIX_EPOCH_SECONDS) as i64
    }

    fn ticks_to_unix_nanos(ticks: u64) -> i64 {
        ((ticks % TICKS_PER_SECOND) * NANOS_PER_TICK) as i64
    }

    impl PlatformMetadataExt for Metadata {
        fn mode(&self) -> u32 {
            let attributes = self.file_attributes();
            let kind = if self.file_type().is_symlink() {
                0o120000
            } else if attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
                0o040000
            } else {
                0o100000
            };
            let mut mode = kind | 0o444;
            if attributes & FILE_ATTRIBUTE_READONLY == 0 {
                mode |= 0o222;
            }
            if kind == 0o040000 {
                mode |= 0o111;
            }
            mode
        }
        fn uid(&self) -> u32 {
            0
        }
        fn gid(&self) -> u32 {
            0
        }
        fn ino(&self) -> u64 {
            // The NTFS file index needs `GetFileInformationByHandle` on an open
            // handle; `Metadata` does not expose one on stable Rust. Report 0.
            0
        }
        fn dev(&self) -> u64 {
            0
        }
        fn nlink(&self) -> u64 {
            // The NTFS link count is handle-derived like the file index; report 1.
            1
        }
        fn atime(&self) -> i64 {
            ticks_to_unix_seconds(self.last_access_time())
        }
        fn atime_nsec(&self) -> i64 {
            ticks_to_unix_nanos(self.last_access_time())
        }
        fn mtime(&self) -> i64 {
            ticks_to_unix_seconds(self.last_write_time())
        }
        fn mtime_nsec(&self) -> i64 {
            ticks_to_unix_nanos(self.last_write_time())
        }
        fn ctime(&self) -> i64 {
            ticks_to_unix_seconds(self.creation_time())
        }
        fn ctime_nsec(&self) -> i64 {
            ticks_to_unix_nanos(self.creation_time())
        }
    }

    impl PlatformFileTypeExt for FileType {
        fn is_block_device(&self) -> bool {
            false
        }
        fn is_char_device(&self) -> bool {
            false
        }
        fn is_fifo(&self) -> bool {
            false
        }
        fn is_socket(&self) -> bool {
            false
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod imp {
    use super::{PlatformFileTypeExt, PlatformMetadataExt};
    use std::fs::{FileType, Metadata};

    impl PlatformMetadataExt for Metadata {
        fn mode(&self) -> u32 {
            0o100644
        }
        fn uid(&self) -> u32 {
            0
        }
        fn gid(&self) -> u32 {
            0
        }
        fn ino(&self) -> u64 {
            0
        }
        fn dev(&self) -> u64 {
            0
        }
        fn nlink(&self) -> u64 {
            1
        }
        fn atime(&self) -> i64 {
            self.accessed()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |duration| duration.as_secs() as i64)
        }
        fn atime_nsec(&self) -> i64 {
            self.accessed()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |duration| i64::from(duration.subsec_nanos()))
        }
        fn mtime(&self) -> i64 {
            self.modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |duration| duration.as_secs() as i64)
        }
        fn mtime_nsec(&self) -> i64 {
            self.modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |duration| i64::from(duration.subsec_nanos()))
        }
        fn ctime(&self) -> i64 {
            self.mtime()
        }
        fn ctime_nsec(&self) -> i64 {
            self.mtime_nsec()
        }
    }

    impl PlatformFileTypeExt for FileType {
        fn is_block_device(&self) -> bool {
            false
        }
        fn is_char_device(&self) -> bool {
            false
        }
        fn is_fifo(&self) -> bool {
            false
        }
        fn is_socket(&self) -> bool {
            false
        }
    }
}
