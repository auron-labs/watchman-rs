use std::ffi::CString;
use std::fs::File;
use std::io;
use std::io::ErrorKind;
use std::mem::MaybeUninit;
use std::os::fd::AsRawFd;
use std::os::fd::FromRawFd;
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use nix::unistd::{Gid, Group, Uid, chown};

use crate::config::Configuration;

const WATCHMAN_RUNTIME_MARKER: &[u8] = b".watchman-runtime\0";

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SockAccess {
    pub group: bool,
    pub others: bool,
}

impl SockAccess {
    pub fn from_config(config: &Configuration) -> io::Result<Self> {
        let Some(value) = config.get_object("sock_access")? else {
            return Ok(Self::default());
        };

        let group = bool_field(&value, "sock_access", "group")?.unwrap_or(false);
        if group {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "sock_access.group requests group access, but runtime sockets are owner-only",
            ));
        }
        let others = bool_field(&value, "sock_access", "others")?.unwrap_or(false);
        if others {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "sock_access.others requests other access, but runtime sockets are owner-only",
            ));
        }

        Ok(Self { group, others })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedGroup {
    pub name: String,
    pub gid: Gid,
}

pub struct DirectoryHandle {
    file: File,
    path: PathBuf,
}

impl DirectoryHandle {
    pub fn open(path: &Path) -> io::Result<Self> {
        let path_cstr = path_to_cstring(path)?;
        let fd = unsafe {
            libc::open(
                path_cstr.as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC | libc::O_DIRECTORY,
            )
        };
        if fd == -1 {
            return Err(io::Error::last_os_error());
        }
        let file = unsafe { File::from_raw_fd(fd) };
        Ok(Self {
            file,
            path: path.to_path_buf(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn as_raw_fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }

    fn stat(&self) -> io::Result<libc::stat> {
        let mut stat = MaybeUninit::<libc::stat>::zeroed();
        let result = unsafe { libc::fstat(self.file.as_raw_fd(), stat.as_mut_ptr()) };
        if result == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { stat.assume_init() })
    }

    pub(crate) fn stat_entry(&self, path: &Path) -> io::Result<libc::stat> {
        let path = path_to_cstring(path)?;
        let mut stat = MaybeUninit::<libc::stat>::zeroed();
        let result = unsafe {
            libc::fstatat(
                self.as_raw_fd(),
                path.as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if result == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { stat.assume_init() })
    }

    pub(crate) fn remove_entry(&self, path: &Path) -> io::Result<()> {
        let path = path_to_cstring(path)?;
        let result = unsafe { libc::unlinkat(self.as_raw_fd(), path.as_ptr(), 0) };
        if result == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn has_runtime_marker(&self, expected_uid: Uid) -> io::Result<bool> {
        let mut stat = MaybeUninit::<libc::stat>::zeroed();
        let result = unsafe {
            libc::fstatat(
                self.file.as_raw_fd(),
                WATCHMAN_RUNTIME_MARKER.as_ptr().cast(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };

        if result == -1 {
            let err = io::Error::last_os_error();
            return match err.kind() {
                ErrorKind::NotFound => Ok(false),
                _ => Err(err),
            };
        }

        let stat = unsafe { stat.assume_init() };
        Ok((stat.st_mode & libc::S_IFMT) == libc::S_IFREG
            && stat.st_uid == expected_uid.as_raw()
            && (stat.st_mode & 0o077) == 0)
    }

    pub fn ensure_runtime_marker(&self, expected_uid: Uid) -> io::Result<()> {
        let fd = unsafe {
            libc::openat(
                self.file.as_raw_fd(),
                WATCHMAN_RUNTIME_MARKER.as_ptr().cast(),
                libc::O_WRONLY | libc::O_CLOEXEC | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW,
                0o600,
            )
        };

        if fd == -1 {
            let err = io::Error::last_os_error();
            if err.kind() == ErrorKind::AlreadyExists {
                return self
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
                    });
            }
            return Err(err);
        }

        unsafe {
            libc::close(fd);
        }
        Ok(())
    }
}

impl ResolvedGroup {
    pub fn from_name(name: &str) -> io::Result<Self> {
        if CString::new(name).is_err() {
            return Err(io::Error::other(format!(
                "getting gid for '{name}' failed: group name contains interior NUL byte"
            )));
        }

        match Group::from_name(name) {
            Ok(Some(group)) => Ok(Self {
                name: name.to_owned(),
                gid: group.gid,
            }),
            Ok(None) => Err(io::Error::new(
                ErrorKind::NotFound,
                format!("group '{name}' does not exist"),
            )),
            Err(err) => Err(io::Error::other(format!(
                "getting gid for '{name}' failed: {err}"
            ))),
        }
    }
}

pub fn directory_group(config: &Configuration) -> io::Result<Option<ResolvedGroup>> {
    optional_group(config, "sock_group")
}

pub fn socket_file_group(config: &Configuration) -> io::Result<Option<ResolvedGroup>> {
    #[cfg(test)]
    if let Some(group) = optional_group(config, "__sock_file_group")? {
        return Ok(Some(group));
    }
    optional_group(config, "sock_group")
}

#[cfg(target_os = "linux")]
pub fn secondary_socket_group(config: &Configuration) -> io::Result<Option<ResolvedGroup>> {
    optional_group(config, "secondary_sock_group")
}

pub fn directory_mode(access: SockAccess) -> u32 {
    let mut mode = libc::S_IRUSR | libc::S_IWUSR | libc::S_IXUSR | libc::S_ISGID;
    if access.group {
        mode |= libc::S_IRGRP | libc::S_IXGRP;
    }
    if access.others {
        mode |= libc::S_IROTH | libc::S_IXOTH;
    }
    #[cfg(target_os = "macos")]
    {
        mode.into()
    }
    #[cfg(not(target_os = "macos"))]
    {
        mode
    }
}

pub fn socket_mode(access: SockAccess) -> u32 {
    let mut mode = libc::S_IRUSR | libc::S_IWUSR;
    if access.group {
        mode |= libc::S_IRGRP | libc::S_IWGRP;
    }
    if access.others {
        mode |= libc::S_IROTH | libc::S_IWOTH;
    }
    #[cfg(target_os = "macos")]
    {
        mode.into()
    }
    #[cfg(not(target_os = "macos"))]
    {
        mode
    }
}

pub fn apply_mode(path: &Path, mode: u32) -> io::Result<()> {
    let path = path_to_cstring(path)?;
    let result = unsafe { libc::chmod(path.as_ptr(), mode as libc::mode_t) };
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn apply_group(path: &Path, group: &ResolvedGroup) -> io::Result<()> {
    chown(path, None, Some(group.gid)).map_err(io::Error::other)
}

pub fn apply_group_to_directory(
    directory: &DirectoryHandle,
    group: &ResolvedGroup,
) -> io::Result<()> {
    let result = unsafe {
        libc::fchown(
            directory.file.as_raw_fd(),
            u32::MAX as libc::uid_t,
            group.gid.as_raw(),
        )
    };
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn apply_mode_to_directory(directory: &DirectoryHandle, mode: u32) -> io::Result<()> {
    let result = unsafe { libc::fchmod(directory.file.as_raw_fd(), mode as libc::mode_t) };
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn validate_directory(path: &Path, expected_uid: Uid) -> io::Result<()> {
    let directory = DirectoryHandle::open(path)?;
    validate_directory_handle(&directory, expected_uid)
}

pub fn validate_directory_handle(directory: &DirectoryHandle, expected_uid: Uid) -> io::Result<()> {
    let metadata = directory.stat()?;
    if (metadata.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("{} is not a directory", directory.path.display()),
        ));
    }
    if metadata.st_uid != expected_uid.as_raw() {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "the owner of {} is uid {} and doesn't match your euid {}",
                directory.path.display(),
                metadata.st_uid,
                expected_uid.as_raw()
            ),
        ));
    }
    if metadata.st_mode & 0o022 != 0 {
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
    fd: RawFd,
    display_path: &Path,
    expected_uid: Uid,
) -> io::Result<()> {
    let mut stat = MaybeUninit::<libc::stat>::zeroed();
    let result = unsafe { libc::fstat(fd, stat.as_mut_ptr()) };
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    let stat = unsafe { stat.assume_init() };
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
    stat: &libc::stat,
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

pub(crate) fn owner_only_access(config: &Configuration) -> io::Result<SockAccess> {
    let access = SockAccess::from_config(config)?;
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
    Ok(access)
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

pub fn validate_socket_group(path: &Path, expected_group: &ResolvedGroup) -> io::Result<()> {
    let metadata = std::fs::metadata(path)?;
    if metadata.gid() != expected_group.gid.as_raw() {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "for socket '{}', gid {} doesn't match expected gid {} (group name {}). Ensure that you are still a member of group {}.",
                path.display(),
                metadata.gid(),
                expected_group.gid.as_raw(),
                expected_group.name,
                expected_group.name,
            ),
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn apply_secondary_group_acl_to_directory(
    directory: &DirectoryHandle,
    group: &ResolvedGroup,
    read: bool,
    write: bool,
    execute: bool,
) -> io::Result<()> {
    let mode = directory.stat()?.st_mode;
    let acl = build_secondary_group_acl(mode, group, read, write, execute);

    let result = unsafe {
        libc::fsetxattr(
            directory.file.as_raw_fd(),
            ACL_EA_ACCESS_NAME.as_ptr().cast(),
            acl.as_ptr().cast(),
            acl.len(),
            0,
        )
    };
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn apply_secondary_group_acl(
    path: &Path,
    group: &ResolvedGroup,
    read: bool,
    write: bool,
    execute: bool,
) -> io::Result<()> {
    let metadata = std::fs::metadata(path)?;
    let acl = build_secondary_group_acl(metadata.mode(), group, read, write, execute);

    let path = path_to_cstring(path)?;
    let result = unsafe {
        libc::setxattr(
            path.as_ptr(),
            ACL_EA_ACCESS_NAME.as_ptr().cast(),
            acl.as_ptr().cast(),
            acl.len(),
            0,
        )
    };
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
const ACL_EA_VERSION: u32 = 0x0002;
#[cfg(target_os = "linux")]
const ACL_UNDEFINED_ID: u32 = u32::MAX;
#[cfg(target_os = "linux")]
const ACL_USER_OBJ: u16 = 0x01;
#[cfg(target_os = "linux")]
const ACL_GROUP_OBJ: u16 = 0x04;
#[cfg(target_os = "linux")]
const ACL_GROUP: u16 = 0x08;
#[cfg(target_os = "linux")]
const ACL_MASK: u16 = 0x10;
#[cfg(target_os = "linux")]
const ACL_OTHER: u16 = 0x20;
#[cfg(target_os = "linux")]
const ACL_EA_ACCESS_NAME: &[u8] = b"system.posix_acl_access\0";

fn optional_group(config: &Configuration, key: &str) -> io::Result<Option<ResolvedGroup>> {
    match config.get_string(key, "")? {
        name if name.is_empty() => Ok(None),
        name => ResolvedGroup::from_name(&name).map(Some),
    }
}

fn bool_field(
    object: &serde_json::Map<String, serde_json::Value>,
    parent: &str,
    field: &str,
) -> io::Result<Option<bool>> {
    let Some(value) = object.get(field) else {
        return Ok(None);
    };
    value.as_bool().map(Some).ok_or_else(|| {
        io::Error::new(
            ErrorKind::InvalidData,
            format!("Expected config value {parent}.{field} to be a boolean"),
        )
    })
}

fn path_to_cstring(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(
            ErrorKind::InvalidInput,
            format!("path contains interior NUL byte: {}", path.display()),
        )
    })
}

#[cfg(target_os = "linux")]
fn build_secondary_group_acl(
    mode: u32,
    group: &ResolvedGroup,
    read: bool,
    write: bool,
    execute: bool,
) -> Vec<u8> {
    let secondary_perm = acl_perm(read, write, execute);
    let group_perm = acl_perm_from_mode(mode, libc::S_IRGRP, libc::S_IWGRP, libc::S_IXGRP);

    let mut acl = Vec::with_capacity(4 + 5 * 8);
    acl.extend_from_slice(&ACL_EA_VERSION.to_le_bytes());
    push_acl_entry(
        &mut acl,
        ACL_USER_OBJ,
        acl_perm_from_mode(mode, libc::S_IRUSR, libc::S_IWUSR, libc::S_IXUSR),
        ACL_UNDEFINED_ID,
    );
    push_acl_entry(&mut acl, ACL_GROUP_OBJ, group_perm, ACL_UNDEFINED_ID);
    push_acl_entry(&mut acl, ACL_GROUP, secondary_perm, group.gid.as_raw());
    push_acl_entry(
        &mut acl,
        ACL_MASK,
        group_perm | secondary_perm,
        ACL_UNDEFINED_ID,
    );
    push_acl_entry(
        &mut acl,
        ACL_OTHER,
        acl_perm_from_mode(mode, libc::S_IROTH, libc::S_IWOTH, libc::S_IXOTH),
        ACL_UNDEFINED_ID,
    );
    acl
}

#[cfg(target_os = "linux")]
fn acl_perm(read: bool, write: bool, execute: bool) -> u16 {
    let mut perm = 0;
    if read {
        perm |= 0x04;
    }
    if write {
        perm |= 0x02;
    }
    if execute {
        perm |= 0x01;
    }
    perm
}

#[cfg(target_os = "linux")]
fn acl_perm_from_mode(mode: u32, read: u32, write: u32, execute: u32) -> u16 {
    acl_perm(mode & read != 0, mode & write != 0, mode & execute != 0)
}

#[cfg(target_os = "linux")]
fn push_acl_entry(buffer: &mut Vec<u8>, tag: u16, perm: u16, id: u32) {
    buffer.extend_from_slice(&tag.to_le_bytes());
    buffer.extend_from_slice(&perm.to_le_bytes());
    buffer.extend_from_slice(&id.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;

    fn config(value: serde_json::Value) -> Configuration {
        Configuration::from_local(serde_json::from_value(value).unwrap())
    }

    #[test]
    fn sock_access_defaults_to_owner_only() {
        let access = SockAccess::from_config(&config(json!({}))).unwrap();
        assert_eq!(access, SockAccess::default());
        assert_eq!(directory_mode(access), 0o2700);
        assert_eq!(socket_mode(access), 0o600);
    }

    #[test]
    fn sock_access_rejects_group_and_other_access() {
        let err = SockAccess::from_config(&config(json!({
            "sock_access": {
                "group": true,
                "others": true,
            }
        })))
        .unwrap_err();

        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
        assert!(err.to_string().contains("sock_access.group"));
    }

    #[cfg(unix)]
    #[test]
    fn socket_fd_validation_uses_fd_metadata() {
        let path = std::env::temp_dir().join(format!(
            "wm-fd-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

        #[cfg(not(target_os = "macos"))]
        {
            assert_eq!(unsafe { libc::fchmod(listener.as_raw_fd(), 0o666) }, 0);

            let err =
                validate_socket_fd(listener.as_raw_fd(), &path, Uid::effective()).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::PermissionDenied);
            assert!(err.to_string().contains("allow group or others to write"));

            assert_eq!(unsafe { libc::fchmod(listener.as_raw_fd(), 0o600) }, 0);

            validate_socket_fd(listener.as_raw_fd(), &path, Uid::effective()).unwrap();
        }

        #[cfg(target_os = "macos")]
        {
            // Darwin sockets report broad synthetic permission bits through
            // fstat and reject fchmod, so the FD check only proves the socket
            // type and owner here. Owner-only permissions are enforced from the
            // bound pathname entry by `validate_socket_stat` instead.
            validate_socket_fd(listener.as_raw_fd(), &path, Uid::effective())
                .expect("Darwin socket FDs report synthetic permissions, not the pathname mode");
        }

        drop(listener);
        let _ = std::fs::remove_file(path);
    }

    #[cfg(unix)]
    fn socket_entry_stat(path: &Path) -> libc::stat {
        let directory = DirectoryHandle::open(path.parent().unwrap()).unwrap();
        directory
            .stat_entry(Path::new(path.file_name().unwrap()))
            .unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn socket_path_entry_validation_enforces_owner_only_permissions() {
        let path = std::env::temp_dir().join(format!(
            "wm-path-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).unwrap();
        let err =
            validate_socket_stat(&socket_entry_stat(&path), &path, Uid::effective()).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::PermissionDenied);
        assert!(err.to_string().contains("allow group or others to write"));

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        validate_socket_stat(&socket_entry_stat(&path), &path, Uid::effective()).unwrap();

        drop(listener);
        let _ = std::fs::remove_file(&path);
    }

    #[cfg(unix)]
    #[test]
    fn socket_path_entry_validation_rejects_non_sockets() {
        let path = std::env::temp_dir().join(format!(
            "wm-path-reg-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, b"not a socket").unwrap();

        let err =
            validate_socket_stat(&socket_entry_stat(&path), &path, Uid::effective()).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert!(err.to_string().contains("is not a Unix socket"));

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn sock_access_rejects_non_object_values() {
        let err = SockAccess::from_config(&config(json!({ "sock_access": "bogus" }))).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert_eq!(
            err.to_string(),
            "Expected config value sock_access to be an object"
        );
    }

    #[test]
    fn sock_access_rejects_non_boolean_fields() {
        let err = SockAccess::from_config(&config(json!({
            "sock_access": {
                "group": "oui",
            }
        })))
        .unwrap_err();

        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert_eq!(
            err.to_string(),
            "Expected config value sock_access.group to be a boolean"
        );
    }

    #[test]
    fn sock_access_group_mode_matches_upstream_defaults() {
        let access = SockAccess {
            group: true,
            others: false,
        };
        assert_eq!(directory_mode(access), 0o2750);
        assert_eq!(socket_mode(access), 0o660);
    }

    #[test]
    fn socket_file_group_honors_hidden_override_in_unit_tests() {
        let group = Group::from_gid(Gid::current())
            .unwrap()
            .unwrap_or_else(|| panic!("current gid {} should resolve", Gid::current().as_raw()));

        let resolved = socket_file_group(&config(json!({
            "__sock_file_group": group.name,
        })))
        .unwrap();

        assert_eq!(
            resolved,
            Some(ResolvedGroup {
                name: group.name,
                gid: group.gid
            })
        );
    }

    #[test]
    fn resolved_group_reports_missing_group_as_not_found() {
        let name = format!("watchman-test-missing-group-{}", std::process::id());

        let err = ResolvedGroup::from_name(&name).unwrap_err();

        assert_eq!(err.kind(), ErrorKind::NotFound);
        assert_eq!(err.to_string(), format!("group '{name}' does not exist"));
    }

    #[test]
    fn resolved_group_reports_invalid_group_name_as_lookup_failure() {
        let name = "bad\0group";

        let err = ResolvedGroup::from_name(name).unwrap_err();

        assert_eq!(err.kind(), ErrorKind::Other);
        assert_eq!(
            err.to_string(),
            "getting gid for 'bad\0group' failed: group name contains interior NUL byte"
        );
    }
}
