//! Where the daemon keeps its runtime files: the socket, discovery file,
//! statefile and logfile.

use std::path::PathBuf;

use super::DaemonOptions;

#[cfg(unix)]
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
#[cfg(unix)]
use std::path::Path;

use anyhow::Context;
#[cfg(unix)]
use nix::fcntl::OFlag;
#[cfg(unix)]
use nix::unistd::Uid;

#[cfg(unix)]
use crate::logging;

#[cfg(unix)]
use super::listener::ensure_runtime_directory;

/// `watchman-<euid>`: the per-user stem of every runtime file name.
#[cfg(unix)]
fn runtime_name() -> String {
    format!("watchman-{}", Uid::effective())
}

#[cfg(unix)]
fn runtime_dir() -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(path) => PathBuf::from(path).join("watchman"),
        None => temp_runtime_dir(),
    }
}

/// The per-user runtime directory under the temp dir, used when
/// `XDG_RUNTIME_DIR` is unset.
#[cfg(unix)]
fn temp_runtime_dir() -> PathBuf {
    std::env::temp_dir().join(runtime_name())
}

#[cfg(unix)]
pub fn default_socket_path() -> PathBuf {
    runtime_dir().join(format!("{}.sock", runtime_name()))
}

#[cfg(windows)]
pub fn default_named_pipe_path() -> anyhow::Result<PathBuf> {
    use windows_sys::Win32::System::WindowsProgramming::GetUserNameW;

    // GetUserNameW returns the local account name, unlike USERNAME which can
    // contain a domain-qualified value. This is the identity upstream uses.
    let mut username = [0_u16; 256];
    let mut length = u32::try_from(username.len()).unwrap_or(u32::MAX);
    // SAFETY: `username` is writable for `length` UTF-16 code units, and
    // `length` points to valid initialized storage as required by GetUserNameW.
    let success = unsafe { GetUserNameW(username.as_mut_ptr(), &raw mut length) };
    if success == 0 || length == 0 {
        return Err(std::io::Error::last_os_error()).context("getting the Windows user name");
    }

    let username = String::from_utf16(&username[..length as usize - 1])
        .context("decoding the Windows user name")?;
    Ok(PathBuf::from(format!(r"\\.\pipe\watchman-{username}")))
}

#[cfg(unix)]
pub fn discovery_file_path() -> PathBuf {
    runtime_dir().join(format!("{}.sockname", runtime_name()))
}

/// The statefile of the default socket replaces the `.sock` extension
/// (`watchman-<euid>.state`), as upstream names it; any other listener appends
/// `.state` to its own name.
#[cfg(unix)]
fn default_statefile_path(listener: &Path) -> PathBuf {
    if listener == default_socket_path() {
        listener.with_extension("state")
    } else {
        listener.with_added_extension("state")
    }
}

/// The statefile the daemon restores and persists: `--statefile`, else the
/// listener's default. Windows has no default location.
pub(super) fn select_statefile(args: &DaemonOptions) -> Option<PathBuf> {
    if args.no_save_state {
        return None;
    }
    #[cfg(unix)]
    {
        Some(
            args.statefile
                .clone()
                .unwrap_or_else(|| default_statefile_path(&args.listener)),
        )
    }
    #[cfg(windows)]
    {
        args.statefile.clone()
    }
}

/// The log of a background daemon that was given none, kept from colliding
/// with the files it rotates into or writes elsewhere.
#[cfg(unix)]
pub(super) fn default_logfile_path(args: &DaemonOptions) -> PathBuf {
    let statefile = select_statefile(args);
    let base = statefile.as_deref().unwrap_or(&args.listener);
    let mut logfile = base.with_extension("log");
    let conflicts = |logfile: &Path, protected: &Path| {
        logfile == protected || logging::rotated_path(logfile) == protected
    };
    while conflicts(&logfile, &args.listener)
        || statefile
            .as_deref()
            .is_some_and(|statefile| conflicts(&logfile, statefile))
    {
        logfile = logfile.with_added_extension("log");
    }
    logfile
}

/// The state file and log file a background daemon listening on `socket`
/// writes when started without `--statefile` and `--logfile`.
#[cfg(unix)]
pub(crate) fn default_state_and_log_files(socket: &Path) -> (Option<PathBuf>, PathBuf) {
    let args = DaemonOptions::listening_on(socket.to_path_buf());
    (select_statefile(&args), default_logfile_path(&args))
}

/// The socket path a running daemon published, which CLI clients connect to.
/// Reads only: a missing or untrusted file is an error, never repaired here.
#[cfg(unix)]
pub fn read_discovery_socket_path() -> anyhow::Result<PathBuf> {
    let discovery_path = discovery_file_path();
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(OFlag::O_NOFOLLOW.bits())
        .open(&discovery_path)
        .with_context(|| format!("opening discovery file {}", discovery_path.display()))?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        anyhow::bail!(
            "watchman discovery file {} is not a regular file",
            discovery_path.display()
        );
    }
    if metadata.uid() != Uid::effective().as_raw() {
        anyhow::bail!(
            "watchman discovery file {} is owned by uid {}, expected {}",
            discovery_path.display(),
            metadata.uid(),
            Uid::effective()
        );
    }
    if metadata.mode() & 0o077 != 0 {
        anyhow::bail!(
            "watchman discovery file {} must not be accessible by group or others",
            discovery_path.display()
        );
    }
    let mut contents = String::new();
    file.read_to_string(&mut contents)?;
    let sockname = contents.trim();
    if sockname.is_empty() {
        anyhow::bail!("watchman discovery file is empty");
    }
    Ok(PathBuf::from(sockname))
}

#[cfg(unix)]
pub(super) fn publish_discovery_socket_path(socket_path: &Path) -> anyhow::Result<()> {
    let runtime_dir = runtime_dir();
    let _runtime_dir =
        ensure_runtime_directory(&runtime_dir, Uid::effective()).with_context(|| {
            format!(
                "preparing discovery runtime directory {}",
                runtime_dir.display()
            )
        })?;
    let discovery_path = discovery_file_path();
    crate::atomic_file::write_file_atomically(
        &discovery_path,
        format!("{}\n", socket_path.display()).as_bytes(),
    )
    .with_context(|| format!("writing discovery file {}", discovery_path.display()))
}

/// Removes the discovery file when it still names `socket_path`; another
/// daemon may have published its own since.
#[cfg(unix)]
pub(super) fn remove_discovery_file_for(socket_path: &Path) {
    if read_discovery_socket_path().is_ok_and(|published| published == socket_path) {
        let _ = std::fs::remove_file(discovery_file_path());
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn args(listener: PathBuf, statefile: Option<PathBuf>, no_save_state: bool) -> DaemonOptions {
        DaemonOptions {
            foreground: false,
            inetd: false,
            no_site_spawner: false,
            listener,
            logfile: None,
            log_level: None,
            verbose: false,
            statefile,
            no_save_state,
            pidfile: None,
        }
    }

    #[test]
    fn statefile_selection_uses_listener_specific_defaults_and_flag_precedence() {
        let default_listener = default_socket_path();
        let custom_listener = PathBuf::from("/tmp/watchman-tests/custom.sock");
        let explicit_statefile = PathBuf::from("/tmp/watchman-tests/explicit.state");

        assert_eq!(
            select_statefile(&args(default_listener.clone(), None, false)),
            Some(default_listener.with_extension("state"))
        );
        assert_eq!(
            select_statefile(&args(custom_listener, None, false)),
            Some(PathBuf::from("/tmp/watchman-tests/custom.sock.state"))
        );
        assert_eq!(
            select_statefile(&args(
                PathBuf::from("/tmp/watchman-tests/custom.sock"),
                Some(explicit_statefile.clone()),
                false,
            )),
            Some(explicit_statefile)
        );
        assert_eq!(
            select_statefile(&args(
                PathBuf::from("/tmp/watchman-tests/custom.sock"),
                Some(PathBuf::from("/tmp/watchman-tests/ignored.state")),
                true,
            )),
            None
        );
    }

    #[test]
    fn default_logfile_avoids_statefile_and_listener_rotation_collisions() {
        let listener = PathBuf::from("/tmp/watchman-tests/listener.sock");

        assert_eq!(
            default_logfile_path(&args(
                listener.clone(),
                Some(PathBuf::from("/tmp/watchman-tests/state.log")),
                false,
            )),
            PathBuf::from("/tmp/watchman-tests/state.log.log")
        );
        assert_eq!(
            default_logfile_path(&args(
                listener,
                Some(PathBuf::from("/tmp/watchman-tests/state.log.1")),
                false,
            )),
            PathBuf::from("/tmp/watchman-tests/state.log.log")
        );
        assert_eq!(
            default_logfile_path(&args(
                PathBuf::from("/tmp/watchman-tests/listener.log"),
                None,
                true,
            )),
            PathBuf::from("/tmp/watchman-tests/listener.log.log")
        );
        assert_eq!(
            default_logfile_path(&args(
                PathBuf::from("/tmp/watchman-tests/listener.log.1"),
                None,
                true,
            )),
            PathBuf::from("/tmp/watchman-tests/listener.log.log")
        );
    }
}
