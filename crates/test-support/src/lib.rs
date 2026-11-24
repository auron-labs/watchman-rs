//! Fixtures shared by the workspace's unit and integration tests. Crates use
//! it as a dev-dependency; it must not depend on the daemon crate.
mod env;
mod fs;
#[cfg(unix)]
mod unix;
mod wait;

pub use env::{EnvVarGuard, env_lock};
pub use fs::{marked_dir, subdir, temp_root, tempdir};
#[cfg(unix)]
pub use unix::{
    FakeCli, connect_unix_stream, query_file_entry, request_command, spawn_fake_daemon,
    wait_for_socket, write_envelope, write_executable,
};
pub use wait::{poll_until, wait_for_absence, wait_for_path, wait_until, wait_until_for};
