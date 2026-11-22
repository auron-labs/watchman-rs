use std::fs::{File, OpenOptions, Permissions};
use std::io;
use std::io::ErrorKind;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use nix::fcntl::{AtFlags, OFlag, openat};
use nix::sys::stat::{FileStat, Mode, fstat, fstatat};
use nix::unistd::{Uid, UnlinkatFlags, unlinkat};

use crate::config::{Configuration, type_error};

const WATCHMAN_RUNTIME_MARKER: &str = ".watchman-runtime";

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
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY)
            .open(path)?;
        Ok(Self {
            file,
            path: path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Stats `path` relative to this directory without following a final symlink.
    pub(crate) fn stat_entry(&self, path: &Path) -> io::Result<FileStat> {
        fstatat(&self.file, path, AtFlags::AT_SYMLINK_NOFOLLOW).map_err(io::Error::from)
    }

    pub(crate) fn remove_entry(&self, path: &Path) -> io::Result<()> {
        unlinkat(&self.file, path, UnlinkatFlags::NoRemoveDir).map_err(io::Error::from)
    }

    #[expect(
        clippy::verbose_bit_mask,
        reason = "the mask names the group and other permission bits"
    )]
    pub fn has_runtime_marker(&self, expected_uid: Uid) -> io::Result<bool> {
        let stat = match self.stat_entry(Path::new(WATCHMAN_RUNTIME_MARKER)) {
            Ok(stat) => stat,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err),
        };
        Ok((stat.st_mode & libc::S_IFMT) == libc::S_IFREG
            && stat.st_uid == expected_uid.as_raw()
            && (stat.st_mode & 0o077) == 0)
    }

    pub fn ensure_runtime_marker(&self, expected_uid: Uid) -> io::Result<()> {
        let created = openat(
            &self.file,
            WATCHMAN_RUNTIME_MARKER,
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
}

pub fn apply_mode(path: &Path, mode: u32) -> io::Result<()> {
    std::fs::set_permissions(path, Permissions::from_mode(mode))
}

pub fn apply_mode_to_directory(directory: &DirectoryHandle, mode: u32) -> io::Result<()> {
    directory.file.set_permissions(Permissions::from_mode(mode))
}

pub fn validate_directory_handle(directory: &DirectoryHandle, expected_uid: Uid) -> io::Result<()> {
    let metadata = directory.file.metadata()?;
    if !metadata.is_dir() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("{} is not a directory", directory.path.display()),
        ));
    }
    if metadata.uid() != expected_uid.as_raw() {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "the owner of {} is uid {} and doesn't match your euid {}",
                directory.path.display(),
                metadata.uid(),
                expected_uid.as_raw()
            ),
        ));
    }
    if metadata.mode() & 0o022 != 0 {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "the permissions on {} allow group or others to write to it. Verify that you own the contents and then fix its permissions by running `chmod 0700 '{}'`",
                directory.path.display(),
                directory.path.display()
            ),
        ));
    }
    Ok(())
}

pub(crate) fn validate_socket_with_display(
    path: &Path,
    display_path: &Path,
    expected_uid: Uid,
) -> io::Result<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    let mode = metadata.mode() as libc::mode_t;
    validate_socket_attributes(
        display_path,
        mode & libc::S_IFMT,
        metadata.uid(),
        mode,
        expected_uid,
    )
}

pub(crate) fn validate_socket_fd(
    fd: impl AsFd,
    display_path: &Path,
    expected_uid: Uid,
) -> io::Result<()> {
    let stat = fstat(fd).map_err(io::Error::from)?;
    // The path is used only to make errors actionable. The FD is the authority
    // for the socket type and owner on every Unix platform. It is also the
    // authority for the permission bits on Linux, where fstat reports them.
    validate_socket_identity(
        display_path,
        stat.st_mode & libc::S_IFMT,
        stat.st_uid,
        expected_uid,
    )?;
    // Darwin reports synthetic 0666 permission bits from fstat on socket FDs
    // and rejects fchmod, so the bound pathname entry has to enforce owner-only
    // access there; `validate_inherited_listener_path` performs that check.
    #[cfg(not(target_os = "macos"))]
    validate_socket_owner_only(display_path, stat.st_mode)?;
    Ok(())
}

/// Validates a socket filesystem entry. `stat` must come from a stat of the
/// bound pathname that does not follow a final symlink, such as the
/// directory-relative `fstatat` performed by `validate_inherited_listener_path`.
pub(crate) fn validate_socket_stat(
    stat: &FileStat,
    display_path: &Path,
    expected_uid: Uid,
) -> io::Result<()> {
    validate_socket_attributes(
        display_path,
        stat.st_mode & libc::S_IFMT,
        stat.st_uid,
        stat.st_mode,
        expected_uid,
    )
}

fn validate_socket_attributes(
    path: &Path,
    file_type: libc::mode_t,
    uid: u32,
    mode: libc::mode_t,
    expected_uid: Uid,
) -> io::Result<()> {
    validate_socket_identity(path, file_type, uid, expected_uid)?;
    validate_socket_owner_only(path, mode)
}

fn validate_socket_identity(
    path: &Path,
    file_type: libc::mode_t,
    uid: u32,
    expected_uid: Uid,
) -> io::Result<()> {
    if file_type != libc::S_IFSOCK {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("{} is not a Unix socket", path.display()),
        ));
    }
    if uid != expected_uid.as_raw() {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "the owner of socket {} is uid {} and doesn't match your euid {}",
                path.display(),
                uid,
                expected_uid.as_raw()
            ),
        ));
    }
    Ok(())
}

fn validate_socket_owner_only(path: &Path, mode: libc::mode_t) -> io::Result<()> {
    if mode & 0o022 != 0 {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "the permissions on socket {} allow group or others to write to it. Verify that you own the socket and then fix its permissions by running `chmod 0600 '{}'`",
                path.display(),
                path.display()
            ),
        ));
    }
    Ok(())
}

/// Rejects configuration that asks for anything other than owner-only runtime
/// sockets: `sock_access` group/others, `sock_group`, or `secondary_sock_group`.
pub(crate) fn require_owner_only_access(config: &Configuration) -> io::Result<()> {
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
            validate_directory_handle(&directory, expected_uid)?;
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
                apply_mode_to_directory(&directory, 0o700)?;
            }
            validate_directory_handle(&directory, expected_uid)?;
            directory.ensure_runtime_marker(expected_uid)?;
            Ok(directory)
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::tempdir;
    use serde_json::json;
    use std::os::unix::net::UnixListener;

    fn config(value: serde_json::Value) -> Configuration {
        Configuration::from_local(serde_json::from_value(value).unwrap())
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
    fn require_owner_only_access_rejects_group_and_other_access() {
        for (value, expected) in [
            (
                json!({"sock_access": {"group": true}}),
                "sock_access.group requests group access, but runtime sockets are owner-only",
            ),
            (
                json!({"sock_access": {"others": true}}),
                "sock_access.others requests other access, but runtime sockets are owner-only",
            ),
            (
                json!({"sock_group": "wheel"}),
                "sock_group requests group access, but runtime sockets are owner-only",
            ),
            (
                json!({"secondary_sock_group": "wheel"}),
                "secondary_sock_group requests secondary-group access, but runtime sockets are owner-only",
            ),
        ] {
            let err = require_owner_only_access(&config(value)).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::PermissionDenied);
            assert_eq!(err.to_string(), expected);
        }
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

    #[test]
    fn socket_fd_validation_uses_fd_metadata() {
        let dir = tempdir();
        let path = dir.path().join("fd.sock");
        let listener = UnixListener::bind(&path).unwrap();

        #[cfg(not(target_os = "macos"))]
        {
            nix::sys::stat::fchmod(&listener, Mode::from_bits_truncate(0o666)).unwrap();

            let err = validate_socket_fd(&listener, &path, Uid::effective()).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::PermissionDenied);
            assert!(err.to_string().contains("allow group or others to write"));

            nix::sys::stat::fchmod(&listener, Mode::from_bits_truncate(0o600)).unwrap();

            validate_socket_fd(&listener, &path, Uid::effective()).unwrap();
        }

        #[cfg(target_os = "macos")]
        {
            // Darwin sockets report broad synthetic permission bits through
            // fstat and reject fchmod, so the FD check only proves the socket
            // type and owner here. Owner-only permissions are enforced from the
            // bound pathname entry by `validate_socket_stat` instead.
            validate_socket_fd(&listener, &path, Uid::effective())
                .expect("Darwin socket FDs report synthetic permissions, not the pathname mode");
        }
    }

    fn socket_entry_stat(path: &Path) -> FileStat {
        let directory = DirectoryHandle::open(path.parent().unwrap()).unwrap();
        directory
            .stat_entry(Path::new(path.file_name().unwrap()))
            .unwrap()
    }

    #[test]
    fn socket_path_entry_validation_enforces_owner_only_permissions() {
        let dir = tempdir();
        let path = dir.path().join("path.sock");
        let _listener = UnixListener::bind(&path).unwrap();

        apply_mode(&path, 0o666).unwrap();
        let err =
            validate_socket_stat(&socket_entry_stat(&path), &path, Uid::effective()).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
        assert!(err.to_string().contains("allow group or others to write"));

        apply_mode(&path, 0o600).unwrap();
        validate_socket_stat(&socket_entry_stat(&path), &path, Uid::effective()).unwrap();
    }

    #[test]
    fn socket_path_entry_validation_rejects_non_sockets() {
        let dir = tempdir();
        let path = dir.path().join("regular");
        std::fs::write(&path, b"not a socket").unwrap();

        let err =
            validate_socket_stat(&socket_entry_stat(&path), &path, Uid::effective()).unwrap_err();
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
        apply_mode(&foreign, 0o700).unwrap();
        let err = ensure_runtime_directory(&foreign, Uid::effective())
            .err()
            .unwrap();
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
    }
}
