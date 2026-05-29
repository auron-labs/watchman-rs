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
        return detect_linux_filesystem_type(path);
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        Ok("unknown".to_string())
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
