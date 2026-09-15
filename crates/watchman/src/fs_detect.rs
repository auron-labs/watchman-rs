/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io;
use std::path::Path;

pub fn detect_filesystem_type(path: &Path) -> io::Result<String> {
    #[cfg(target_os = "linux")]
    {
        detect_linux_filesystem_type(path)
    }

    #[cfg(not(target_os = "linux"))]
    {
        detect_non_linux_filesystem_type(path)
    }
}

/// Reports the filesystem label exposed by the pinned Watchman compatibility
/// profile. Linux Watchman 4.9 reports `unknown` for the profile's ext4 and
/// tmpfs roots, so protocol root status and `illegal_fstypes` admission use
/// that label while [`detect_filesystem_type`] remains the native detector for
/// non-contract callers.
pub fn detect_watchman_filesystem_type(path: &Path) -> io::Result<String> {
    let native_type = detect_filesystem_type(path)?;

    #[cfg(target_os = "linux")]
    {
        let _ = native_type;
        Ok("unknown".to_string())
    }

    #[cfg(not(target_os = "linux"))]
    {
        Ok(native_type)
    }
}

pub fn detect_case_sensitivity(path: &Path) -> io::Result<bool> {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let canonical = std::fs::canonicalize(path)?;
        let path = CString::new(canonical.as_os_str().as_bytes()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "root path contains interior null byte",
            )
        })?;

        let result = unsafe { libc::pathconf(path.as_ptr(), libc::_PC_CASE_SENSITIVE) };
        if result == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(result != 0)
    }

    #[cfg(target_os = "windows")]
    {
        let _ = path;
        Ok(false)
    }

    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        let _ = path;
        Ok(true)
    }
}

#[cfg(target_os = "linux")]
fn detect_linux_filesystem_type(path: &Path) -> io::Result<String> {
    let canonical = std::fs::canonicalize(path)?;
    let canonical_text = canonical.to_string_lossy();
    let mounts = std::fs::read_to_string("/proc/self/mounts")?;

    let mut best_mount = "";
    let mut best_fs = "unknown";
    for line in mounts.lines() {
        let mut parts = line.split_whitespace();
        let _device = parts.next();
        let Some(mount_point) = parts.next() else {
            continue;
        };
        let Some(fs_type) = parts.next() else {
            continue;
        };

        let is_prefix = canonical_text == mount_point
            || canonical_text
                .strip_prefix(mount_point)
                .is_some_and(|tail| mount_point.ends_with('/') || tail.starts_with('/'));

        if is_prefix && mount_point.len() >= best_mount.len() {
            best_mount = mount_point;
            best_fs = fs_type;
        }
    }

    Ok(best_fs.to_string())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::{detect_filesystem_type, detect_watchman_filesystem_type};

    #[test]
    fn linux_profile_maps_native_filesystem_type_to_unknown() {
        let path = std::env::current_dir().unwrap();
        assert!(!detect_filesystem_type(&path).unwrap().is_empty());
        assert_eq!(detect_watchman_filesystem_type(&path).unwrap(), "unknown");
    }
}

#[cfg(target_os = "macos")]
fn detect_non_linux_filesystem_type(path: &Path) -> io::Result<String> {
    use std::ffi::CStr;
    use std::ffi::CString;
    use std::mem::MaybeUninit;
    use std::os::unix::ffi::OsStrExt;

    let canonical = std::fs::canonicalize(path)?;
    let path = CString::new(canonical.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "root path contains interior null byte",
        )
    })?;

    let mut statfs = MaybeUninit::<libc::statfs>::uninit();
    let rc = unsafe { libc::statfs(path.as_ptr(), statfs.as_mut_ptr()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }

    let statfs = unsafe { statfs.assume_init() };
    let fstype = unsafe { CStr::from_ptr(statfs.f_fstypename.as_ptr()) };
    Ok(fstype.to_string_lossy().into_owned())
}

#[cfg(all(not(target_os = "linux"), not(target_os = "macos")))]
fn detect_non_linux_filesystem_type(path: &Path) -> io::Result<String> {
    let _ = path;
    Ok("unknown".to_string())
}
