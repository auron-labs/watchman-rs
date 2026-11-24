//! The Unix-socket endpoint: runtime-directory ownership, owner-only socket
//! creation, and validation of a listener inherited from inetd.

use std::fs::{File, OpenOptions, Permissions};
use std::io;
use std::io::ErrorKind;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, anyhow};
use nix::errno::Errno;
use nix::fcntl::{AtFlags, OFlag, openat};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::stat::{FileStat, Mode, SFlag, fstat, fstatat, lstat};
use nix::unistd::{Uid, UnlinkatFlags, unlinkat};

use super::DaemonOptions;
use crate::config::{Configuration, type_error};

use super::connection::ClientStream;
use super::paths;
use super::{ACCEPT_POLL, Acceptor};

/// Marks a directory as created by watchman, so the daemon never takes over a
/// directory it did not make.
const RUNTIME_MARKER: &str = ".watchman-runtime";

/// Permission bits of watchman-owned paths.
const RUNTIME_DIR_CREATE_MODE: u32 = 0o700;
/// The socket directory is also setgid so entries inherit its group.
const SOCKET_DIR_MODE: u32 = 0o2700;
const SOCKET_MODE: u32 = 0o600;
const GROUP_OTHER_WRITE: Mode = Mode::S_IWGRP.union(Mode::S_IWOTH);
const GROUP_OTHER_ACCESS: Mode = Mode::S_IRWXG.union(Mode::S_IRWXO);

pub struct DirectoryHandle {
    file: File,
    path: PathBuf,
}

impl AsFd for DirectoryHandle {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }
}

impl DirectoryHandle {
    fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(OFlag::O_DIRECTORY.bits())
            .open(path)?;
        Ok(Self {
            file,
            path: path.to_path_buf(),
        })
    }

    fn stat_entry(&self, path: &Path) -> io::Result<FileStat> {
        fstatat(&self.file, path, AtFlags::AT_SYMLINK_NOFOLLOW).map_err(io::Error::from)
    }

    fn remove_entry(&self, path: &Path) -> io::Result<()> {
        unlinkat(&self.file, path, UnlinkatFlags::NoRemoveDir).map_err(io::Error::from)
    }

    fn set_mode(&self, mode: u32) -> io::Result<()> {
        self.file.set_permissions(Permissions::from_mode(mode))
    }

    fn has_runtime_marker(&self, expected_uid: Uid) -> io::Result<bool> {
        let stat = match self.stat_entry(Path::new(RUNTIME_MARKER)) {
            Ok(stat) => stat,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err),
        };
        let entry = Entry::from_stat(&stat);
        Ok(entry.file_type == SFlag::S_IFREG
            && entry.uid == expected_uid.as_raw()
            && !entry.mode.intersects(GROUP_OTHER_ACCESS))
    }

    fn ensure_runtime_marker(&self, expected_uid: Uid) -> io::Result<()> {
        let created = openat(
            &self.file,
            RUNTIME_MARKER,
            OFlag::O_WRONLY | OFlag::O_CLOEXEC | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW,
            Mode::from_bits_truncate(0o600),
        )
        .map_err(io::Error::from);
        match created {
            Ok(_) => Ok(()),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => self
                .has_runtime_marker(expected_uid)?
                .then_some(())
                .ok_or_else(|| {
                    io::Error::new(
                        ErrorKind::PermissionDenied,
                        format!(
                            "{} is missing a valid watchman runtime marker",
                            self.path.display()
                        ),
                    )
                }),
            Err(err) => Err(err),
        }
    }

    fn validate(&self, expected_uid: Uid) -> io::Result<()> {
        let entry = Entry::from_stat(&fstat(&self.file).map_err(io::Error::from)?);
        if entry.file_type != SFlag::S_IFDIR {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!("{} is not a directory", self.path.display()),
            ));
        }
        require_owner("", &self.path, entry.uid, expected_uid)?;
        require_not_group_other_writable(
            "",
            &self.path,
            entry.mode,
            "contents",
            RUNTIME_DIR_CREATE_MODE,
        )
    }
}

/// `kind` is `""` for a directory or `"socket "` for a socket, so the messages
/// read "the owner of <path>" and "the owner of socket <path>".
fn require_owner(kind: &str, path: &Path, uid: u32, expected_uid: Uid) -> io::Result<()> {
    if uid == expected_uid.as_raw() {
        return Ok(());
    }
    Err(io::Error::new(
        ErrorKind::PermissionDenied,
        format!(
            "the owner of {kind}{} is uid {uid} and doesn't match your euid {}",
            path.display(),
            expected_uid.as_raw()
        ),
    ))
}

/// The advice names the `owned` thing to verify and the mode to restore.
fn require_not_group_other_writable(
    kind: &str,
    path: &Path,
    mode: Mode,
    owned: &str,
    restore_mode: u32,
) -> io::Result<()> {
    if !mode.intersects(GROUP_OTHER_WRITE) {
        return Ok(());
    }
    Err(io::Error::new(
        ErrorKind::PermissionDenied,
        format!(
            "the permissions on {kind}{path} allow group or others to write to it. Verify that you own the {owned} and then fix its permissions by running `chmod {restore_mode:04o} '{path}'`",
            path = path.display(),
        ),
    ))
}

/// Type, owner and permission bits of a filesystem entry.
struct Entry {
    file_type: SFlag,
    uid: u32,
    mode: Mode,
}

impl Entry {
    fn from_stat(stat: &FileStat) -> Self {
        Self {
            file_type: SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT,
            uid: stat.st_uid,
            mode: Mode::from_bits_truncate(stat.st_mode),
        }
    }

    fn require_socket_owned_by(&self, path: &Path, expected_uid: Uid) -> io::Result<()> {
        if self.file_type != SFlag::S_IFSOCK {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                format!("{} is not a Unix socket", path.display()),
            ));
        }
        require_owner("socket ", path, self.uid, expected_uid)
    }

    fn require_owner_only_socket(&self, path: &Path) -> io::Result<()> {
        require_not_group_other_writable("socket ", path, self.mode, "socket", SOCKET_MODE)
    }

    fn validate_socket(&self, path: &Path, expected_uid: Uid) -> io::Result<()> {
        self.require_socket_owned_by(path, expected_uid)?;
        self.require_owner_only_socket(path)
    }
}

/// Validates the socket at `path` without following a final symlink.
/// `display_path` only makes errors actionable.
fn validate_socket(path: &Path, display_path: &Path, expected_uid: Uid) -> io::Result<()> {
    let stat = lstat(path).map_err(io::Error::from)?;
    Entry::from_stat(&stat).validate_socket(display_path, expected_uid)
}

fn validate_socket_fd(fd: impl AsFd, display_path: &Path, expected_uid: Uid) -> io::Result<()> {
    let stat = fstat(fd).map_err(io::Error::from)?;
    let entry = Entry::from_stat(&stat);
    // The FD is the authority for the socket type and owner on every Unix
    // platform. Darwin reports synthetic 0666 permission bits from fstat on
    // socket FDs and rejects fchmod, so the bound pathname entry enforces
    // owner-only access there; `validate_inherited_listener_path` checks it.
    entry.require_socket_owned_by(display_path, expected_uid)?;
    #[cfg(not(target_os = "macos"))]
    entry.require_owner_only_socket(display_path)?;
    Ok(())
}

/// Rejects configuration that asks for anything other than owner-only runtime
/// sockets: `sock_access` group/others, `sock_group`, or `secondary_sock_group`.
fn require_owner_only_access(config: &Configuration) -> io::Result<()> {
    if let Some(access) = config.get_object("sock_access")? {
        for (field, kind) in [("group", "group"), ("others", "other")] {
            let Some(requested) = access.get(field) else {
                continue;
            };
            let requested = requested
                .as_bool()
                .ok_or_else(|| type_error(&format!("sock_access.{field}"), "a boolean"))?;
            if requested {
                return Err(io::Error::new(
                    ErrorKind::PermissionDenied,
                    format!(
                        "sock_access.{field} requests {kind} access, but runtime sockets are owner-only"
                    ),
                ));
            }
        }
    }
    for (key, kind) in [
        ("sock_group", "group"),
        ("secondary_sock_group", "secondary-group"),
    ] {
        if !config.get_string(key, "")?.is_empty() {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                format!("{key} requests {kind} access, but runtime sockets are owner-only"),
            ));
        }
    }
    Ok(())
}

pub fn ensure_runtime_directory(path: &Path, expected_uid: Uid) -> io::Result<DirectoryHandle> {
    match DirectoryHandle::open(path) {
        Ok(directory) => {
            directory.validate(expected_uid)?;
            if !directory.has_runtime_marker(expected_uid)? {
                return Err(io::Error::new(
                    ErrorKind::PermissionDenied,
                    format!(
                        "refusing to mutate existing socket directory {} because it is not a watchman-managed runtime directory",
                        path.display()
                    ),
                ));
            }
            Ok(directory)
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            let mut created = false;
            match std::fs::create_dir(path) {
                Ok(()) => created = true,
                Err(create_err) if create_err.kind() == ErrorKind::AlreadyExists => {}
                Err(create_err) => return Err(create_err),
            }

            let directory = DirectoryHandle::open(path)?;
            if created {
                directory.set_mode(RUNTIME_DIR_CREATE_MODE)?;
            }
            directory.validate(expected_uid)?;
            directory.ensure_runtime_marker(expected_uid)?;
            Ok(directory)
        }
        Err(err) => Err(err),
    }
}

/// Sets a read timeout on a socket. A timeout only bounds I/O, so a platform
/// that cannot apply one leaves it unset: some reject socket timeouts outright,
/// and Darwin returns EINVAL from setsockopt(SO_RCVTIMEO/SO_SNDTIMEO) once the
/// peer has already closed. The standard library's own rejected zero-duration
/// timeout carries no OS errno, so it stays an error instead of being mistaken
/// for the closed-peer condition.
fn set_unix_stream_read_timeout(stream: &UnixStream, duration: Option<Duration>) -> io::Result<()> {
    match stream.set_read_timeout(duration) {
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::PermissionDenied | ErrorKind::Unsupported
            ) || err.raw_os_error() == Some(Errno::EINVAL as i32) =>
        {
            Ok(())
        }
        result => result,
    }
}

impl ClientStream for UnixStream {
    fn set_idle_timeout(&mut self, timeout: Duration) -> io::Result<()> {
        set_unix_stream_read_timeout(self, Some(timeout))
    }
}

pub(super) struct UnixAcceptor {
    listener: UnixListener,
}

impl Acceptor for UnixAcceptor {
    type Stream = UnixStream;

    fn accept(&mut self) -> io::Result<Option<UnixStream>> {
        let mut ready = [PollFd::new(self.listener.as_fd(), PollFlags::POLLIN)];
        let timeout = PollTimeout::try_from(ACCEPT_POLL).map_err(io::Error::other)?;
        match poll(&mut ready, timeout) {
            Ok(0) | Err(Errno::EINTR) => return Ok(None),
            Ok(_) => {}
            Err(err) => return Err(err.into()),
        }
        match self.listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false)?;
                Ok(Some(stream))
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => Ok(None),
            Err(err) => Err(err),
        }
    }
}

/// Where the daemon listens: a socket it creates in an owned runtime
/// directory, or a listener inherited from inetd.
pub(super) struct Endpoint {
    socket_path: PathBuf,
    /// `None` when the listener is inherited, so the socket is not ours to
    /// create or remove.
    directory: Option<DirectoryHandle>,
}

impl Endpoint {
    /// Checks the socket configuration and prepares the socket directory,
    /// before anything is bound.
    pub(super) fn prepare(args: &DaemonOptions, config: &Configuration) -> anyhow::Result<Self> {
        require_owner_only_access(config)
            .context("validating owner-only runtime socket configuration")?;
        let socket_path = args.listener.clone();
        let directory = if args.inetd {
            None
        } else {
            Some(prepare_socket_directory(&socket_path)?)
        };
        Ok(Self {
            socket_path,
            directory,
        })
    }

    pub(super) fn sockname(&self) -> String {
        self.socket_path.display().to_string()
    }

    pub(super) fn bind(&self) -> anyhow::Result<UnixAcceptor> {
        let listener = match &self.directory {
            Some(directory) => bind_owned_socket(&self.socket_path, directory)?,
            None => inherited_inetd_listener(&self.socket_path)?,
        };
        listener.set_nonblocking(true)?;
        Ok(UnixAcceptor { listener })
    }

    /// Publishes the socket path where CLI clients discover it.
    pub(super) fn publish(&self) -> anyhow::Result<()> {
        paths::publish_discovery_socket_path(&self.socket_path)
    }

    pub(super) fn cleanup(&self) {
        if self.directory.is_some() {
            let _ = std::fs::remove_file(&self.socket_path);
        }
        paths::remove_discovery_file_for(&self.socket_path);
    }
}

fn socket_name(socket_path: &Path) -> anyhow::Result<&Path> {
    socket_path.file_name().map(Path::new).ok_or_else(|| {
        anyhow!(
            "socket path '{}' must include a file name",
            socket_path.display()
        )
    })
}

fn socket_parent(socket_path: &Path) -> anyhow::Result<&Path> {
    socket_path.parent().ok_or_else(|| {
        anyhow!(
            "socket path '{}' must include a parent directory",
            socket_path.display()
        )
    })
}

fn prepare_socket_directory(socket_path: &Path) -> anyhow::Result<DirectoryHandle> {
    let directory_path = socket_parent(socket_path)?;
    let directory =
        ensure_runtime_directory(directory_path, Uid::effective()).with_context(|| {
            format!(
                "refusing to use socket directory {}",
                directory_path.display()
            )
        })?;
    directory.set_mode(SOCKET_DIR_MODE).with_context(|| {
        format!(
            "setting permissions on socket directory {}",
            directory.path.display()
        )
    })?;
    Ok(directory)
}

fn configure_socket_file(socket_path: &Path, display_path: &Path) -> anyhow::Result<()> {
    std::fs::set_permissions(socket_path, Permissions::from_mode(SOCKET_MODE))
        .with_context(|| format!("setting permissions on socket {}", display_path.display()))?;
    validate_socket(socket_path, display_path, Uid::effective())
        .with_context(|| format!("validating owner-only socket {}", display_path.display()))
}

fn validate_socket_directory(socket_path: &Path) -> anyhow::Result<DirectoryHandle> {
    let directory_path = socket_parent(socket_path)?;
    let refusal = || {
        format!(
            "refusing to use socket directory {}",
            directory_path.display()
        )
    };
    let directory = DirectoryHandle::open(directory_path).with_context(refusal)?;
    directory.validate(Uid::effective()).with_context(refusal)?;
    Ok(directory)
}

fn validate_existing_socket_path(path: &Path, display_path: &Path) -> anyhow::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => validate_socket(path, display_path, Uid::effective()).with_context(|| {
            format!(
                "refusing to replace insecure socket {}",
                display_path.display()
            )
        }),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => {
            Err(err).with_context(|| format!("checking existing socket {}", display_path.display()))
        }
    }
}

fn validate_inherited_listener_path(
    listener: &UnixListener,
    socket_path: &Path,
) -> anyhow::Result<()> {
    let bound_path = listener
        .local_addr()
        .context("reading inherited listener address")?
        .as_pathname()
        .map(Path::to_path_buf);
    match bound_path {
        Some(bound_path) if bound_path == socket_path => {}
        Some(bound_path) => anyhow::bail!(
            "configured socket path {} does not match inherited listener path {}",
            socket_path.display(),
            bound_path.display()
        ),
        None => anyhow::bail!(
            "inherited listener has no filesystem socket path; expected {}",
            socket_path.display()
        ),
    }

    let directory = validate_socket_directory(socket_path)?;
    let checking = || format!("checking inherited socket {}", socket_path.display());
    let directory_stat = directory
        .stat_entry(socket_name(socket_path)?)
        .with_context(checking)?;
    // The directory-relative stat is the authority for the socket type, owner,
    // and permissions. It does not follow a final symlink, and the inode
    // comparison below proves the pathname still resolves to this entry. On
    // Darwin this is the only authority for owner-only permissions.
    Entry::from_stat(&directory_stat)
        .validate_socket(socket_path, Uid::effective())
        .with_context(checking)?;

    let path_stat = lstat(socket_path)
        .map_err(io::Error::from)
        .with_context(checking)?;
    if path_stat.st_dev != directory_stat.st_dev || path_stat.st_ino != directory_stat.st_ino {
        anyhow::bail!(
            "configured socket path {} changed while validating the inherited listener",
            socket_path.display()
        );
    }

    // Linux gives a bound Unix socket FD a synthetic sockfs device/inode, so it
    // cannot be numerically compared with the pathname's filesystem entry. The
    // FD's bound address proves the association; the directory-relative stat
    // and path stat prove that the configured name resolves to one stable entry.
    Ok(())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn bind_owned_socket(
    socket_path: &Path,
    directory: &DirectoryHandle,
) -> anyhow::Result<UnixListener> {
    let socket_name = socket_name(socket_path)?;
    #[cfg(target_os = "linux")]
    let bind_path = {
        use std::os::fd::AsRawFd;
        PathBuf::from("/proc/self/fd")
            .join(directory.as_fd().as_raw_fd().to_string())
            .join(socket_name)
    };
    #[cfg(not(target_os = "linux"))]
    let bind_path = socket_path.to_path_buf();

    // Unix has no bindat(2). Resolve the bind path through the open, validated
    // directory descriptor so an untrusted user cannot redirect it between the
    // validation, unlink, and bind operations. The remaining unlink-to-bind
    // interval is fail-closed: group/other users cannot create a replacement,
    // while the trusted owner racing itself can only make bind fail with
    // address-in-use.
    replace_owned_socket(&bind_path, socket_name, socket_path, directory)
}

#[cfg(target_os = "macos")]
fn bind_owned_socket(
    socket_path: &Path,
    directory: &DirectoryHandle,
) -> anyhow::Result<UnixListener> {
    let socket_name = socket_name(socket_path)?;
    let current_directory = DirectoryHandle::open(Path::new("."))
        .context("opening current directory before binding socket")?;
    nix::unistd::fchdir(directory)
        .context("entering validated socket directory before binding socket")?;

    // macOS does not guarantee that /dev/fd/<dirfd>/<name> is traversable.
    // Unix has no bindat(2), so bind the basename while the validated directory
    // is the working directory, then restore it before returning on every path.
    // The remaining unlink-to-bind interval is fail-closed: group/other users
    // cannot create a replacement, while the trusted owner racing itself can
    // only make bind fail with address-in-use.
    let result = replace_owned_socket(socket_name, socket_name, socket_path, directory);
    nix::unistd::fchdir(&current_directory)
        .context("restoring current directory after binding socket")?;
    result
}

fn replace_owned_socket(
    bind_path: &Path,
    socket_name: &Path,
    display_path: &Path,
    directory: &DirectoryHandle,
) -> anyhow::Result<UnixListener> {
    validate_existing_socket_path(bind_path, display_path)?;
    match directory.remove_entry(socket_name) {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err)
                .with_context(|| format!("removing existing socket {}", display_path.display()));
        }
    }

    let listener = UnixListener::bind(bind_path)
        .with_context(|| format!("binding socket {}", display_path.display()))?;
    configure_socket_file(bind_path, display_path)?;
    Ok(listener)
}

fn inherited_inetd_listener(socket_path: &Path) -> anyhow::Result<UnixListener> {
    let listener = UnixListener::from(
        std::io::stdin()
            .as_fd()
            .try_clone_to_owned()
            .context("failed to dup inetd listener fd")?,
    );
    validate_socket_fd(&listener, socket_path, Uid::effective())
        .map_err(anyhow::Error::from)
        .and_then(|()| validate_inherited_listener_path(&listener, socket_path))
        .with_context(|| {
            format!(
                "refusing to use inherited listener for socket {}",
                socket_path.display()
            )
        })?;
    Ok(listener)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use test_support::tempdir;

    fn config(value: serde_json::Value) -> Configuration {
        Configuration::from_local(serde_json::from_value(value).unwrap())
    }

    fn set_mode(path: &Path, mode: u32) {
        std::fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn require_owner_only_access_accepts_default_and_explicit_owner_only_config() {
        require_owner_only_access(&config(json!({}))).unwrap();
        require_owner_only_access(&config(json!({
            "sock_access": { "group": false, "others": false },
        })))
        .unwrap();
    }

    #[test]
    fn require_owner_only_access_rejects_malformed_sock_access() {
        for (value, expected) in [
            (
                json!({"sock_access": "bogus"}),
                "Expected config value sock_access to be an object",
            ),
            (
                json!({"sock_access": {"group": "oui"}}),
                "Expected config value sock_access.group to be a boolean",
            ),
        ] {
            let err = require_owner_only_access(&config(value)).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidData);
            assert_eq!(err.to_string(), expected);
        }
    }

    fn socket_entry(path: &Path) -> Entry {
        let directory = DirectoryHandle::open(path.parent().unwrap()).unwrap();
        Entry::from_stat(
            &directory
                .stat_entry(Path::new(path.file_name().unwrap()))
                .unwrap(),
        )
    }

    #[test]
    fn socket_path_entry_validation_rejects_non_sockets() {
        let dir = tempdir();
        let path = dir.path().join("regular");
        std::fs::write(&path, b"not a socket").unwrap();

        let err = socket_entry(&path)
            .validate_socket(&path, Uid::effective())
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("is not a Unix socket"));
    }

    #[test]
    fn runtime_directory_is_claimed_once_and_reopened_only_with_its_marker() {
        let dir = tempdir();
        let runtime = dir.path().join("run");

        let created = ensure_runtime_directory(&runtime, Uid::effective()).unwrap();
        assert!(created.has_runtime_marker(Uid::effective()).unwrap());
        ensure_runtime_directory(&runtime, Uid::effective()).unwrap();

        let foreign = dir.path().join("foreign");
        std::fs::create_dir(&foreign).unwrap();
        set_mode(&foreign, 0o700);
        let err = ensure_runtime_directory(&foreign, Uid::effective())
            .err()
            .unwrap();
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
    }

    #[test]
    fn socket_timeout_setup_tolerates_closed_peer_but_rejects_zero_duration() {
        let (stream, peer) = UnixStream::pair().unwrap();
        drop(peer);
        set_unix_stream_read_timeout(&stream, Some(Duration::from_millis(250)))
            .expect("a closed peer should not fail read timeout setup");

        let (stream, _peer) = UnixStream::pair().unwrap();
        let err = set_unix_stream_read_timeout(&stream, Some(Duration::ZERO))
            .expect_err("a zero duration is not a valid timeout");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
    }
}
