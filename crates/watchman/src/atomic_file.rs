/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io::{self, Write};
use std::path::Path;

/// Replaces `path` so readers see either the old or the new contents, never a
/// partial write. The temporary file lives beside `path` so the final rename
/// stays on one filesystem; it is removed if any step fails.
pub(crate) fn write_file_atomically(path: &Path, contents: &[u8]) -> io::Result<()> {
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.write_all(contents)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|err| err.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn atomic_write_replaces_contents_and_leaves_no_temporary_file() {
        let dir = test_support::tempdir();
        let target = dir.path().join("state.json");

        write_file_atomically(&target, b"first").unwrap();
        write_file_atomically(&target, b"second").unwrap();

        assert_eq!(fs::read(&target).unwrap(), b"second");
        let entries: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(entries, vec![target]);
    }

    #[test]
    fn atomic_write_fails_without_creating_a_missing_directory() {
        let dir = test_support::tempdir();
        let target = dir.path().join("missing").join("state.json");

        let err = write_file_atomically(&target, b"data").unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }
}
