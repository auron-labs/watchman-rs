#![expect(
    clippy::expect_used,
    reason = "fixtures fail the calling test by panicking"
)]

use std::path::{Path, PathBuf};

use tempfile::TempDir;

/// A scratch directory removed on drop. The short prefix keeps Unix socket
/// paths created inside it under the `sun_path` limit even when `TMPDIR` is
/// long.
pub fn tempdir() -> TempDir {
    TempDir::with_prefix("wm-").expect("create test directory")
}

/// A scratch directory together with its canonical path. The daemon registers
/// roots by canonical path, so fixtures must compare against it on platforms
/// where the temp dir is reached through a symlink.
pub fn temp_root() -> (TempDir, PathBuf) {
    let dir = tempdir();
    let path = std::fs::canonicalize(dir.path()).expect("temp dir should canonicalize");
    (dir, path)
}

/// Creates `name` inside `dir` and returns its canonical path.
pub fn subdir(dir: &TempDir, name: &str) -> PathBuf {
    let path = dir.path().join(name);
    std::fs::create_dir_all(&path).expect("create test subdirectory");
    std::fs::canonicalize(&path).expect("canonicalize test subdirectory")
}

/// Creates `path` with an empty `.watchmanconfig` (so it is a watchable
/// project root) and returns its canonical path.
pub fn marked_dir(path: &Path) -> PathBuf {
    std::fs::create_dir_all(path).expect("create marked directory");
    std::fs::write(path.join(".watchmanconfig"), b"{}\n").expect("write root marker");
    std::fs::canonicalize(path).expect("canonicalize marked directory")
}
