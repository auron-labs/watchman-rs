/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io;
use std::path::Path;

/// Reports the filesystem label exposed by the pinned Watchman compatibility
/// profile. Linux Watchman 4.9 reports `unknown` for the profile's ext4 and
/// tmpfs roots, so protocol root status and `illegal_fstypes` admission use
/// that label; other platforms report the native filesystem type name.
pub fn detect_watchman_filesystem_type(path: &Path) -> io::Result<String> {
    #[cfg(target_os = "linux")]
    {
        std::fs::canonicalize(path)?;
        Ok("unknown".to_string())
    }

    #[cfg(not(target_os = "linux"))]
    {
        detect_non_linux_filesystem_type(path)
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
#[expect(
    clippy::unnecessary_wraps,
    reason = "shares its signature with the macOS variant"
)]
fn detect_non_linux_filesystem_type(path: &Path) -> io::Result<String> {
    let _ = path;
    Ok("unknown".to_string())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::detect_watchman_filesystem_type;

    #[test]
    fn linux_profile_reports_unknown_for_existing_roots_and_rejects_missing_ones() {
        let dir = crate::test_support::tempdir();
        assert_eq!(
            detect_watchman_filesystem_type(dir.path()).unwrap(),
            "unknown"
        );

        let err = detect_watchman_filesystem_type(&dir.path().join("missing")).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }
}
