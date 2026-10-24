/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use crate::args::Args;
#[cfg(unix)]
use crate::config::{Configuration, initialize_global_config_for_daemon};
use crate::daemon_diagnostics::DaemonDiagnostics;
use crate::logging;
#[cfg(windows)]
use crate::named_pipe::NamedPipeServer;
use crate::process_lock::ProcessLock;
use crate::protocol::{Encoding, ProtocolState, RequestSync};
use crate::protocol_value;
use crate::root::RootDiagnosticsSnapshot;
use crate::session::ClientSession;
use crate::signals;
#[cfg(unix)]
use crate::socket_perms::{
    DirectoryHandle, SockAccess, apply_mode, apply_mode_to_directory, directory_mode,
    ensure_runtime_directory, owner_only_access, socket_mode, validate_directory_handle,
    validate_socket_fd, validate_socket_stat, validate_socket_with_display,
};
use anyhow::Context;
use anyhow::anyhow;
#[cfg(unix)]
use nix::unistd::Uid;
use serde_json::json;
use std::io::ErrorKind;
use std::io::{Read, Write};
use std::ops::{Deref, DerefMut};
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::fd::FromRawFd;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::thread;

#[cfg(test)]
const BSER_INT8: u8 = 0x03;
#[cfg(test)]
const BSER_INT16: u8 = 0x04;
#[cfg(test)]
const BSER_INT32: u8 = 0x05;
#[cfg(test)]
const BSER_INT64: u8 = 0x06;
#[cfg(unix)]
const PROXY_IO_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

#[cfg(unix)]
fn apply_socket_timeout(result: std::io::Result<()>) -> anyhow::Result<()> {
    match result {
        Ok(()) => Ok(()),
        // A timeout only bounds I/O; callers still observe EOF or a
        // nonblocking WouldBlock. Some platforms reject socket timeouts
        // outright, and Darwin returns EINVAL from setsockopt(SO_RCVTIMEO/
        // SO_SNDTIMEO) once the peer has already closed the connection. Leave
        // the timeout unset in those cases. The standard library's own
        // rejected zero-duration timeout carries no OS errno, so it stays an
        // error instead of being mistaken for the closed-peer condition.
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::PermissionDenied | ErrorKind::Unsupported
            ) || err.raw_os_error() == Some(libc::EINVAL) =>
        {
            Ok(())
        }
        Err(err) => Err(err.into()),
    }
}

#[cfg(unix)]
pub fn set_unix_stream_read_timeout(
    stream: &std::os::unix::net::UnixStream,
    duration: Option<std::time::Duration>,
) -> anyhow::Result<()> {
    apply_socket_timeout(stream.set_read_timeout(duration))
}

#[cfg(unix)]
pub fn set_unix_stream_write_timeout(
    stream: &std::os::unix::net::UnixStream,
    duration: Option<std::time::Duration>,
) -> anyhow::Result<()> {
    apply_socket_timeout(stream.set_write_timeout(duration))
}

struct SessionCleanup {
    state: Arc<Mutex<ProtocolState>>,
    diagnostics: Arc<DaemonDiagnostics>,
    session_id: u64,
}

const SLOW_GLOBAL_LOCK_HOLD: std::time::Duration = std::time::Duration::from_millis(100);

struct ProtocolStateGuard<'a> {
    guard: Option<MutexGuard<'a, ProtocolState>>,
    diagnostics: &'a DaemonDiagnostics,
    acquired_at: std::time::Instant,
}

impl Deref for ProtocolStateGuard<'_> {
    type Target = ProtocolState;

    fn deref(&self) -> &Self::Target {
        self.guard
            .as_deref()
            .expect("protocol state guard is present")
    }
}

impl DerefMut for ProtocolStateGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.guard
            .as_deref_mut()
            .expect("protocol state guard is present")
    }
}

impl Drop for ProtocolStateGuard<'_> {
    fn drop(&mut self) {
        let held_for = self.acquired_at.elapsed();
        self.diagnostics.global_lock_released();
        drop(self.guard.take());
        if held_for >= SLOW_GLOBAL_LOCK_HOLD {
            let _ = logging::write_log(
                logging::LogLevel::Err,
                &format!("slow global protocol-state lock hold: {held_for:?}"),
            );
        }
    }
}

fn lock_protocol_state<'a>(
    state: &'a Mutex<ProtocolState>,
    diagnostics: &'a DaemonDiagnostics,
) -> ProtocolStateGuard<'a> {
    let guard = state.lock().unwrap_or_else(|err| err.into_inner());
    track_protocol_state_guard(guard, diagnostics)
}

fn try_lock_protocol_state<'a>(
    state: &'a Mutex<ProtocolState>,
    diagnostics: &'a DaemonDiagnostics,
) -> Option<ProtocolStateGuard<'a>> {
    match state.try_lock() {
        Ok(guard) => Some(track_protocol_state_guard(guard, diagnostics)),
        Err(TryLockError::WouldBlock) => None,
        Err(TryLockError::Poisoned(err)) => {
            Some(track_protocol_state_guard(err.into_inner(), diagnostics))
        }
    }
}

fn track_protocol_state_guard<'a>(
    guard: MutexGuard<'a, ProtocolState>,
    diagnostics: &'a DaemonDiagnostics,
) -> ProtocolStateGuard<'a> {
    let acquired_at = std::time::Instant::now();
    diagnostics.global_lock_acquired();
    ProtocolStateGuard {
        guard: Some(guard),
        diagnostics,
        acquired_at,
    }
}

#[derive(Debug)]
enum ReadRequestResult {
    Request(Vec<u8>),
    Idle,
    Closed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct NegotiatedEncoding {
    format: Encoding,
    capabilities: u32,
}

impl NegotiatedEncoding {
    fn bser(version: u8, capabilities: u32) -> anyhow::Result<Self> {
        let format = match version {
            1 => Encoding::BserV1,
            2 => Encoding::BserV2,
            _ => return Err(anyhow!("unsupported BSER version: {version}")),
        };
        Ok(Self {
            format,
            capabilities: if matches!(format, Encoding::BserV2) {
                capabilities
            } else {
                0
            },
        })
    }

    fn is_bser(self) -> bool {
        matches!(self.format, Encoding::BserV1 | Encoding::BserV2)
    }
}

impl From<Encoding> for NegotiatedEncoding {
    fn from(format: Encoding) -> Self {
        Self {
            format,
            capabilities: 0,
        }
    }
}

impl Drop for SessionCleanup {
    fn drop(&mut self) {
        lock_protocol_state(&self.state, &self.diagnostics)
            .clear_daemon_session_subscriptions(self.session_id);
    }
}

pub fn run_foreground(args: Args) -> anyhow::Result<()> {
    // A background daemon re-execs this same binary in `--foreground` mode and
    // hands over the inherited startup-status and pidfile-lock descriptors
    // through the environment. Forking the live client process would abort on
    // Darwin once CoreFoundation/FSEvents has been initialized, so the daemon
    // always starts from a freshly executed process instead.
    #[cfg(unix)]
    if let Some(startup) = BackgroundStartup::from_env()? {
        return run_background_daemon(args, startup);
    }

    let _process_lock = acquire_lock(&args)?;
    publish_pid(&args, _process_lock.as_ref())?;
    serve(args, None)
}

#[cfg(unix)]
pub fn spawn_background(args: Args) -> anyhow::Result<()> {
    // Acquire the lock in the launcher so a competing instance fails before a
    // daemon is started, then hand the still-locked descriptor to the child.
    let process_lock = acquire_lock(&args)?;
    let lock_fd = process_lock
        .as_ref()
        .map(ProcessLock::make_inheritable)
        .transpose()?;

    let (mut parent_pipe, child_fd) = startup_status_pipe()?;
    let mut command = background_daemon_command(&args)?;
    command.env(
        BACKGROUND_STARTUP_STATUS_FD_ENV,
        child_fd.as_raw_fd().to_string(),
    );
    if let Some(lock_fd) = lock_fd {
        command.env(BACKGROUND_LOCK_FD_ENV, lock_fd.to_string());
    }

    let mut child = command
        .spawn()
        .context("spawning the background watchman daemon")?;
    drop(child_fd);
    drop(process_lock);

    let status = read_startup_status(&mut parent_pipe);
    // The daemon is long-lived, so only reap it when it already exited (for
    // example, the exit-after-bind test hook); otherwise the launcher exits and
    // the daemon is reparented while still holding the inherited lock.
    let _ = child.try_wait();
    status
}

/// Builds the `--foreground` re-exec of this binary that becomes the background
/// daemon. Every daemon argument travels through the existing CLI parser so the
/// child reconstructs exactly the same `Args` as the launcher.
#[cfg(unix)]
fn background_daemon_command(args: &Args) -> anyhow::Result<std::process::Command> {
    use crate::args::{
        FOREGROUND, LOGFILE, NO_SAVE_STATE, NO_SITE_SPAWNER, PIDFILE, STARTUP_LOG_LEVEL, STATEFILE,
        UNIX_LISTENER_PATH, VERBOSE,
    };

    let executable = std::env::current_exe().context("resolving the watchman executable path")?;
    let mut command = std::process::Command::new(executable);
    command
        .arg(FOREGROUND)
        .arg(UNIX_LISTENER_PATH)
        .arg(&args.unix_listener_path);
    if let Some(logfile) = args.logfile.as_ref() {
        command.arg(LOGFILE).arg(logfile);
    }
    if let Some(log_level) = args.log_level {
        command
            .arg(STARTUP_LOG_LEVEL)
            .arg(log_level.startup_value().to_string());
    }
    if let Some(statefile) = args.statefile.as_ref() {
        command.arg(STATEFILE).arg(statefile);
    }
    if args.no_save_state {
        command.arg(NO_SAVE_STATE);
    }
    if let Some(pidfile) = args.pidfile.as_ref() {
        command.arg(PIDFILE).arg(pidfile);
    }
    if args.verbose {
        command.arg(VERBOSE);
    }
    if args.no_site_spawner {
        command.arg(NO_SITE_SPAWNER);
    }
    Ok(command)
}

#[cfg(unix)]
const BACKGROUND_STARTUP_STATUS_FD_ENV: &str = "WATCHMAN_RUST_BACKGROUND_STATUS_FD";
#[cfg(unix)]
const BACKGROUND_LOCK_FD_ENV: &str = "WATCHMAN_RUST_BACKGROUND_LOCK_FD";

/// Startup descriptors handed to a re-exec'd background daemon.
#[cfg(unix)]
struct BackgroundStartup {
    status: std::fs::File,
    lock: Option<ProcessLock>,
}

#[cfg(unix)]
impl BackgroundStartup {
    fn from_env() -> anyhow::Result<Option<Self>> {
        let Some(status_fd) = take_inherited_fd(BACKGROUND_STARTUP_STATUS_FD_ENV)? else {
            return Ok(None);
        };
        let status = unsafe { std::fs::File::from_raw_fd(status_fd) };
        set_close_on_exec(status_fd, true)?;
        let lock = match take_inherited_fd(BACKGROUND_LOCK_FD_ENV)? {
            Some(fd) => Some(ProcessLock::from_inherited_fd(fd)?),
            None => None,
        };
        Ok(Some(Self { status, lock }))
    }
}

#[cfg(unix)]
fn take_inherited_fd(key: &str) -> anyhow::Result<Option<std::os::fd::RawFd>> {
    let Some(value) = std::env::var_os(key) else {
        return Ok(None);
    };
    // Drop the internal contract from the environment so daemon-spawned
    // children cannot inherit a stale descriptor number.
    std::env::remove_var(key);
    let text = value
        .to_str()
        .ok_or_else(|| anyhow!("{key} is not valid UTF-8"))?;
    let fd = text
        .parse::<std::os::fd::RawFd>()
        .with_context(|| format!("parsing {key}"))?;
    Ok(Some(fd))
}

#[cfg(unix)]
fn run_background_daemon(mut args: Args, mut startup: BackgroundStartup) -> anyhow::Result<()> {
    let result = (|| -> anyhow::Result<()> {
        detach_background_daemon(args.verbose)?;
        if args.logfile.is_none() {
            args.logfile = Some(default_logfile_path(&args));
            if args.log_level.is_none() {
                args.log_level = Some(logging::LogLevel::Debug);
            }
        }
        publish_pid(&args, startup.lock.as_ref())?;
        serve(args, Some(&mut startup.status))
    })();
    if let Err(err) = &result {
        let _ = write_startup_status(&mut startup.status, Err(anyhow!(err.to_string())));
    }
    result
}

#[cfg(unix)]
fn detach_background_daemon(keep_stderr: bool) -> anyhow::Result<()> {
    if unsafe { libc::setsid() } == -1 {
        return Err(std::io::Error::last_os_error()).context("setsid failed");
    }
    std::env::set_current_dir("/").context("failed to chdir to root")?;
    detach_stdio_to_dev_null(keep_stderr)
}

#[cfg(windows)]
pub fn spawn_background(args: Args) -> anyhow::Result<()> {
    let pipe_path = args
        .named_pipe_path
        .as_deref()
        .context("Windows daemon requires --named-pipe-path")?;
    let executable = std::env::current_exe().context("resolving the watchman executable path")?;
    let mut command = std::process::Command::new(executable);
    command
        .arg("--foreground")
        .arg("--named-pipe-path")
        .arg(pipe_path);
    if let Some(logfile) = args.logfile {
        command.arg("--logfile").arg(logfile);
    }
    if let Some(log_level) = args.log_level {
        command.arg("--log-level").arg(log_level.as_str());
    }
    if let Some(statefile) = args.statefile {
        command.arg("--statefile").arg(statefile);
    }
    if args.no_save_state {
        command.arg("--no-save-state");
    }
    if let Some(pidfile) = args.pidfile {
        command.arg("--pidfile").arg(pidfile);
    }
    command
        .spawn()
        .context("spawning the Windows watchman daemon")?;
    Ok(())
}

#[cfg(not(any(unix, windows)))]
pub fn spawn_background(args: Args) -> anyhow::Result<()> {
    run_foreground(args)
}

fn acquire_lock(args: &Args) -> anyhow::Result<Option<ProcessLock>> {
    if let Some(pidfile) = args.pidfile.as_ref() {
        let lock = ProcessLock::try_acquire(pidfile)?;
        return Ok(Some(lock));
    }
    Ok(None)
}

fn publish_pid(args: &Args, process_lock: Option<&ProcessLock>) -> anyhow::Result<()> {
    if args.pidfile.is_some() {
        if let Some(lock) = process_lock {
            lock.write_pid()?;
        }
    }
    Ok(())
}

#[cfg(unix)]
pub fn discovery_file_path() -> std::path::PathBuf {
    let base = runtime_dir();
    base.join(format!("watchman-{}.sockname", unsafe { libc::geteuid() }))
}

#[cfg(unix)]
pub fn default_socket_path() -> std::path::PathBuf {
    runtime_dir().join(format!("watchman-{}.sock", unsafe { libc::geteuid() }))
}

#[cfg(unix)]
fn default_statefile_path(unix_listener_path: &std::path::Path) -> std::path::PathBuf {
    if unix_listener_path == default_socket_path() {
        return unix_listener_path.with_extension("state");
    }

    let mut file_name = unix_listener_path
        .file_name()
        .unwrap_or_else(|| std::ffi::OsStr::new("watchman"))
        .to_os_string();
    file_name.push(".state");
    unix_listener_path.with_file_name(file_name)
}

#[cfg(unix)]
fn select_statefile(args: &Args) -> Option<std::path::PathBuf> {
    if args.no_save_state {
        return None;
    }

    args.statefile
        .clone()
        .or_else(|| Some(default_statefile_path(&args.unix_listener_path)))
}

#[cfg(unix)]
fn default_logfile_path(args: &Args) -> std::path::PathBuf {
    let statefile = select_statefile(args);
    let base = statefile.as_deref().unwrap_or(&args.unix_listener_path);
    let mut logfile = base.with_extension("log");
    while log_path_conflicts_with(&logfile, &args.unix_listener_path)
        || statefile
            .as_deref()
            .is_some_and(|statefile| log_path_conflicts_with(&logfile, statefile))
    {
        let mut file_name = logfile
            .file_name()
            .unwrap_or_else(|| std::ffi::OsStr::new("watchman"))
            .to_os_string();
        file_name.push(".log");
        logfile.set_file_name(file_name);
    }
    logfile
}

#[cfg(unix)]
fn log_path_conflicts_with(logfile: &std::path::Path, protected_path: &std::path::Path) -> bool {
    logfile == protected_path || logging::rotated_path(logfile) == protected_path
}

#[cfg(unix)]
fn runtime_dir() -> std::path::PathBuf {
    if let Some(path) = std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from) {
        return path.join("watchman");
    }

    std::env::temp_dir().join(format!("watchman-{}", unsafe { libc::geteuid() }))
}

#[cfg(unix)]
fn ensure_discovery_runtime_dir() -> anyhow::Result<DirectoryHandle> {
    let path = runtime_dir();
    ensure_runtime_directory(&path, Uid::effective())
        .with_context(|| format!("preparing discovery runtime directory {}", path.display()))
}

#[cfg(unix)]
pub fn read_discovery_socket_path() -> anyhow::Result<std::path::PathBuf> {
    let _runtime_dir = ensure_discovery_runtime_dir()?;
    let discovery_path = discovery_file_path();
    let path_cstr = std::ffi::CString::new(discovery_path.as_os_str().as_bytes())?;
    let fd = unsafe {
        libc::open(
            path_cstr.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if fd == -1 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("opening discovery file {}", discovery_path.display()));
    }
    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        anyhow::bail!(
            "watchman discovery file {} is not a regular file",
            discovery_path.display()
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        if metadata.uid() != unsafe { libc::geteuid() } {
            anyhow::bail!(
                "watchman discovery file {} is owned by uid {}, expected {}",
                discovery_path.display(),
                metadata.uid(),
                unsafe { libc::geteuid() }
            );
        }
        if metadata.mode() & 0o077 != 0 {
            anyhow::bail!(
                "watchman discovery file {} must not be accessible by group or others",
                discovery_path.display()
            );
        }
    }
    let mut contents = String::new();
    file.read_to_string(&mut contents)?;
    let sockname = contents.trim();
    if sockname.is_empty() {
        anyhow::bail!("watchman discovery file is empty");
    }
    Ok(std::path::PathBuf::from(sockname))
}

#[cfg(unix)]
struct SocketPermissions {
    access: SockAccess,
    directory: DirectoryHandle,
}

#[cfg(unix)]
fn prepare_socket_path(
    socket_path: &std::path::Path,
    access: SockAccess,
) -> anyhow::Result<SocketPermissions> {
    let directory_path = socket_path.parent().ok_or_else(|| {
        anyhow!(
            "socket path '{}' must include a parent directory",
            socket_path.display()
        )
    })?;

    let directory =
        ensure_runtime_directory(directory_path, Uid::effective()).with_context(|| {
            format!(
                "refusing to use socket directory {}",
                directory_path.display()
            )
        })?;

    apply_mode_to_directory(&directory, directory_mode(access)).with_context(|| {
        format!(
            "setting permissions on socket directory {}",
            directory.path().display()
        )
    })?;

    Ok(SocketPermissions { access, directory })
}

#[cfg(unix)]
fn configure_socket_file(
    socket_path: &std::path::Path,
    display_path: &std::path::Path,
    permissions: &SocketPermissions,
) -> anyhow::Result<()> {
    apply_mode(socket_path, socket_mode(permissions.access))
        .with_context(|| format!("setting permissions on socket {}", display_path.display()))?;
    validate_socket_with_display(socket_path, display_path, Uid::effective())
        .with_context(|| format!("validating owner-only socket {}", display_path.display()))
}

#[cfg(unix)]
fn serve(args: Args, startup_status: Option<&mut std::fs::File>) -> anyhow::Result<()> {
    signals::install_signal_handlers();
    let owns_socket_path = !args.inetd;
    let config_warning =
        initialize_global_config_for_daemon().context("loading global watchman config")?;
    let config = Configuration::global().expect("daemon global config was initialized");
    let access =
        owner_only_access(&config).context("validating owner-only runtime socket configuration")?;
    let socket_permissions = if owns_socket_path {
        Some(prepare_socket_path(&args.unix_listener_path, access)?)
    } else {
        None
    };
    logging::initialize_with_stderr(
        args.logfile.as_deref(),
        args.log_level.unwrap_or(logging::LogLevel::Err),
        args.verbose,
        args.foreground,
    )?;
    if let Some(err) = config_warning {
        let _ = logging::write_log(
            logging::LogLevel::Err,
            &format!("failed to load global watchman config: {err}"),
        );
    }
    let listener = if args.inetd {
        inherited_inetd_listener(&args.unix_listener_path)?
    } else {
        bind_owned_socket(
            &args.unix_listener_path,
            socket_permissions
                .as_ref()
                .expect("owned socket path should have prepared permissions"),
        )?
    };
    listener.set_nonblocking(true)?;
    let statefile = select_statefile(&args);
    let (initial_state, warnings) = ProtocolState::restore_from_statefile(statefile)?;
    let diagnostics = initial_state.daemon_diagnostics();
    let root_diagnostics = initial_state.root_diagnostics_snapshot();
    let state = Arc::new(Mutex::new(initial_state));
    for warning in warnings {
        let _ = logging::write_log(logging::LogLevel::Err, &warning);
    }

    publish_discovery_socket_path(&args.unix_listener_path)?;
    if let Some(pipe) = startup_status {
        write_startup_status(pipe, Ok(()))?;
    }

    if std::env::var_os("WATCHMAN_RUST_EXIT_AFTER_BIND").is_some() {
        return Ok(());
    }

    let socket_path = args.unix_listener_path.clone();
    let pidfile_path = args.pidfile.clone();
    let sockname = args.unix_listener_path.display().to_string();

    loop {
        if signals::should_stop() {
            break;
        }
        let (stream, _) = match listener.accept() {
            Ok(result) => result,
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                if let Some(mut state) = try_lock_protocol_state(&state, &diagnostics) {
                    for error in state.poll_runtime_activity() {
                        let _ = logging::write_log(logging::LogLevel::Err, &error);
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
                continue;
            }
            Err(err) => return Err(err.into()),
        };
        stream.set_nonblocking(false)?;
        let state = Arc::clone(&state);
        let client_diagnostics = Arc::clone(&diagnostics);
        let proxy_diagnostics = Arc::clone(&diagnostics);
        let client_root_diagnostics = Arc::clone(&root_diagnostics);
        let sockname = sockname.clone();
        thread::spawn(move || {
            let result = (|| -> anyhow::Result<()> {
                set_unix_stream_read_timeout(&stream, Some(std::time::Duration::from_millis(50)))?;
                handle_client(
                    stream,
                    state,
                    &sockname,
                    client_diagnostics,
                    client_root_diagnostics,
                    move |stream, state, request_bytes, request| {
                        let should_proxy = {
                            let state = lock_protocol_state(state, &proxy_diagnostics);
                            state.should_proxy_saved_state_subscription(request)
                        };
                        if !should_proxy {
                            return Ok(false);
                        }
                        let delegated = {
                            let state = lock_protocol_state(state, &proxy_diagnostics);
                            state.open_cpp_delegate_stream()?
                        };
                        let Some(mut delegated) = delegated else {
                            return Ok(false);
                        };
                        delegated.write_all(request_bytes)?;
                        proxy_connection(stream.try_clone()?, delegated)?;
                        Ok(true)
                    },
                )
            })();
            if let Err(err) = result {
                let _ = logging::write_log(
                    logging::LogLevel::Err,
                    &format!("client disconnected: {err:#}"),
                );
            }
        });
    }

    lock_protocol_state(&state, &diagnostics).persist_and_sync()?;
    drop(listener);
    cleanup_runtime_artifacts(&socket_path, pidfile_path.as_deref(), owns_socket_path);
    Ok(())
}

#[cfg(windows)]
fn serve(args: Args, _startup_status: Option<&mut std::fs::File>) -> anyhow::Result<()> {
    serve_named_pipe(args)
}

#[cfg(windows)]
fn serve_named_pipe(args: Args) -> anyhow::Result<()> {
    signals::install_signal_handlers();
    logging::initialize_with_stderr(
        args.logfile.as_deref(),
        args.log_level.unwrap_or(logging::LogLevel::Err),
        args.verbose,
        args.foreground,
    )?;
    let pipe_path = args
        .named_pipe_path
        .as_deref()
        .context("Windows daemon requires --named-pipe-path")?;
    let statefile = if args.no_save_state {
        None
    } else {
        args.statefile.clone()
    };
    let (initial_state, warnings) = ProtocolState::restore_from_statefile(statefile)?;
    let diagnostics = initial_state.daemon_diagnostics();
    let root_diagnostics = initial_state.root_diagnostics_snapshot();
    let state = Arc::new(Mutex::new(initial_state));
    for warning in warnings {
        let _ = logging::write_log(logging::LogLevel::Err, &warning);
    }

    let mut pipe = NamedPipeServer::create(pipe_path)
        .with_context(|| format!("creating named pipe {}", pipe_path.display()))?;
    if std::env::var_os("WATCHMAN_RUST_EXIT_AFTER_BIND").is_some() {
        return Ok(());
    }

    let sockname = pipe_path.display().to_string();
    loop {
        if signals::should_stop() {
            break;
        }
        if !pipe.poll_connect()? {
            std::thread::sleep(std::time::Duration::from_millis(25));
            continue;
        }

        let stream = pipe.into_file();
        // A named-pipe instance accepts only one client. Create the replacement before
        // dispatching this client so another client can connect while it is being served.
        pipe = NamedPipeServer::create(pipe_path)
            .with_context(|| format!("creating named pipe {}", pipe_path.display()))?;
        let state = Arc::clone(&state);
        let diagnostics = Arc::clone(&diagnostics);
        let root_diagnostics = Arc::clone(&root_diagnostics);
        let sockname = sockname.clone();
        thread::spawn(move || {
            if let Err(err) = handle_client(
                stream,
                state,
                &sockname,
                diagnostics,
                root_diagnostics,
                |_stream, _state, _, _| Ok(false),
            ) {
                let _ = logging::write_log(
                    logging::LogLevel::Err,
                    &format!("client disconnected: {err:#}"),
                );
            }
        });
    }

    lock_protocol_state(&state, &diagnostics).persist_and_sync()?;
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn serve(_args: Args, _startup_status: Option<&mut std::fs::File>) -> anyhow::Result<()> {
    anyhow::bail!("watchman-rs daemon does not support this platform")
}

#[cfg(unix)]
fn validate_socket_directory(socket_path: &std::path::Path) -> anyhow::Result<DirectoryHandle> {
    let directory_path = socket_path.parent().ok_or_else(|| {
        anyhow!(
            "socket path '{}' must include a parent directory",
            socket_path.display()
        )
    })?;
    let directory = DirectoryHandle::open(directory_path).with_context(|| {
        format!(
            "refusing to use socket directory {}",
            directory_path.display()
        )
    })?;
    validate_directory_handle(&directory, Uid::effective()).with_context(|| {
        format!(
            "refusing to use socket directory {}",
            directory_path.display()
        )
    })?;
    Ok(directory)
}

#[cfg(unix)]
fn validate_existing_socket_path(
    socket_path: &std::path::Path,
    display_path: &std::path::Path,
) -> anyhow::Result<()> {
    match std::fs::symlink_metadata(socket_path) {
        Ok(_) => validate_socket_with_display(socket_path, display_path, Uid::effective())
            .with_context(|| {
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

#[cfg(unix)]
fn validate_inherited_listener_path(
    listener: &UnixListener,
    socket_path: &std::path::Path,
) -> anyhow::Result<()> {
    let bound_path = listener
        .local_addr()
        .context("reading inherited listener address")?
        .as_pathname()
        .map(std::path::Path::to_path_buf);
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
    let socket_name = socket_path.file_name().ok_or_else(|| {
        anyhow!(
            "socket path '{}' must include a file name",
            socket_path.display()
        )
    })?;
    let socket_name = std::path::Path::new(socket_name);
    let directory_stat = directory
        .stat_entry(socket_name)
        .with_context(|| format!("checking inherited socket {}", socket_path.display()))?;
    // The directory-relative stat is the authority for the socket type, owner,
    // and permissions. It does not follow a final symlink, and the inode
    // comparison below proves the pathname still resolves to this entry. On
    // Darwin this is the only authority for owner-only permissions, because
    // fstat on the socket FD reports synthetic 0666 bits and fchmod is
    // unsupported.
    validate_socket_stat(&directory_stat, socket_path, Uid::effective())
        .with_context(|| format!("checking inherited socket {}", socket_path.display()))?;

    let path_metadata = std::fs::symlink_metadata(socket_path)
        .with_context(|| format!("checking inherited socket {}", socket_path.display()))?;
    if path_metadata.dev() != directory_stat.st_dev as u64
        || path_metadata.ino() != directory_stat.st_ino as u64
    {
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
    socket_path: &std::path::Path,
    permissions: &SocketPermissions,
) -> anyhow::Result<UnixListener> {
    let socket_name = socket_path.file_name().ok_or_else(|| {
        anyhow!(
            "socket path '{}' must include a file name",
            socket_path.display()
        )
    })?;
    let socket_name = std::path::Path::new(socket_name);
    let bind_path = descriptor_relative_socket_path(
        permissions.directory.as_raw_fd(),
        socket_path,
        socket_name,
    );

    // Unix has no bindat(2). Resolve the bind path through the open, validated
    // directory descriptor so an untrusted user cannot redirect it between the
    // validation, unlink, and bind operations. The remaining unlink-to-bind
    // interval is fail-closed: group/other users cannot create a replacement,
    // while the trusted owner racing itself can only make bind fail with
    // address-in-use.
    replace_owned_socket(&bind_path, socket_name, socket_path, permissions)
}

#[cfg(target_os = "macos")]
fn bind_owned_socket(
    socket_path: &std::path::Path,
    permissions: &SocketPermissions,
) -> anyhow::Result<UnixListener> {
    let socket_name = socket_path.file_name().ok_or_else(|| {
        anyhow!(
            "socket path '{}' must include a file name",
            socket_path.display()
        )
    })?;
    let socket_name = std::path::Path::new(socket_name);
    let current_directory = DirectoryHandle::open(std::path::Path::new("."))
        .context("opening current directory before binding socket")?;
    if unsafe { libc::fchdir(permissions.directory.as_raw_fd()) } == -1 {
        return Err(std::io::Error::last_os_error())
            .context("entering validated socket directory before binding socket");
    }

    // macOS does not guarantee that /dev/fd/<dirfd>/<name> is traversable.
    // Unix has no bindat(2), so bind the basename while the validated directory
    // is the working directory, then restore it before returning on every path.
    // The remaining unlink-to-bind interval is fail-closed: group/other users
    // cannot create a replacement, while the trusted owner racing itself can
    // only make bind fail with address-in-use.
    let result = replace_owned_socket(socket_name, socket_name, socket_path, permissions);
    let restore_result = unsafe { libc::fchdir(current_directory.as_raw_fd()) };
    if restore_result == -1 {
        return Err(std::io::Error::last_os_error())
            .context("restoring current directory after binding socket");
    }
    result
}

#[cfg(unix)]
fn replace_owned_socket(
    bind_path: &std::path::Path,
    socket_name: &std::path::Path,
    display_path: &std::path::Path,
    permissions: &SocketPermissions,
) -> anyhow::Result<UnixListener> {
    validate_existing_socket_path(bind_path, display_path)?;
    match permissions.directory.remove_entry(socket_name) {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err)
                .with_context(|| format!("removing existing socket {}", display_path.display()));
        }
    }

    let listener = UnixListener::bind(bind_path)
        .with_context(|| format!("binding socket {}", display_path.display()))?;
    configure_socket_file(bind_path, display_path, permissions)?;
    Ok(listener)
}

#[cfg(target_os = "linux")]
fn descriptor_relative_socket_path(
    directory_fd: std::os::fd::RawFd,
    _socket_path: &std::path::Path,
    socket_name: &std::path::Path,
) -> std::path::PathBuf {
    std::path::PathBuf::from("/proc/self/fd")
        .join(directory_fd.to_string())
        .join(socket_name)
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn descriptor_relative_socket_path(
    _directory_fd: std::os::fd::RawFd,
    socket_path: &std::path::Path,
    _socket_name: &std::path::Path,
) -> std::path::PathBuf {
    socket_path.to_path_buf()
}

#[cfg(unix)]
fn inherited_inetd_listener(socket_path: &std::path::Path) -> anyhow::Result<UnixListener> {
    let fd = unsafe { libc::dup(libc::STDIN_FILENO) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).context("failed to dup inetd listener fd");
    }
    let listener = unsafe { UnixListener::from_raw_fd(fd) };
    validate_inherited_listener(&listener, socket_path).with_context(|| {
        format!(
            "refusing to use inherited listener for socket {}",
            socket_path.display()
        )
    })?;
    Ok(listener)
}

#[cfg(unix)]
fn validate_inherited_listener(
    listener: &UnixListener,
    socket_path: &std::path::Path,
) -> anyhow::Result<()> {
    validate_socket_fd(listener.as_raw_fd(), socket_path, Uid::effective())?;
    validate_inherited_listener_path(listener, socket_path)
}

#[cfg(unix)]
fn startup_status_pipe() -> anyhow::Result<(std::fs::File, std::fs::File)> {
    let mut fds = [0; 2];
    unsafe {
        if libc::pipe(fds.as_mut_ptr()) != 0 {
            return Err(std::io::Error::last_os_error()).context("pipe failed");
        }
    }
    let read_pipe = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let write_pipe = unsafe { std::fs::File::from_raw_fd(fds[1]) };
    // Only the write end crosses `exec` into the re-exec'd daemon; the read end
    // stays in the launcher.
    set_close_on_exec(fds[0], true)?;
    set_close_on_exec(fds[1], false)?;
    Ok((read_pipe, write_pipe))
}

#[cfg(unix)]
fn set_close_on_exec(fd: std::os::fd::RawFd, enabled: bool) -> anyhow::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags == -1 {
        return Err(std::io::Error::last_os_error()).context("reading descriptor flags");
    }
    let updated = if enabled {
        flags | libc::FD_CLOEXEC
    } else {
        flags & !libc::FD_CLOEXEC
    };
    if unsafe { libc::fcntl(fd, libc::F_SETFD, updated) } == -1 {
        return Err(std::io::Error::last_os_error()).context("updating descriptor flags");
    }
    Ok(())
}

#[cfg(unix)]
fn write_startup_status(
    pipe: &mut std::fs::File,
    result: anyhow::Result<()>,
) -> anyhow::Result<()> {
    match result {
        Ok(()) => pipe.write_all(b"ok\n")?,
        Err(err) => pipe.write_all(format!("err:{err}\n").as_bytes())?,
    }
    pipe.flush()?;
    Ok(())
}

#[cfg(unix)]
fn read_startup_status(pipe: &mut std::fs::File) -> anyhow::Result<()> {
    let mut status = String::new();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(pipe), &mut status)?;
    match status.trim() {
        "ok" => Ok(()),
        "" => Err(anyhow!(
            "background daemon exited before reporting startup status"
        )),
        message => {
            if let Some(err) = message.strip_prefix("err:") {
                Err(anyhow!(err.to_string()))
            } else {
                Err(anyhow!(format!("unexpected startup status: {message}")))
            }
        }
    }
}

#[cfg(unix)]
fn publish_discovery_socket_path(socket_path: &std::path::Path) -> anyhow::Result<()> {
    let runtime_dir = ensure_discovery_runtime_dir()?;
    let discovery_path = discovery_file_path();
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let temp_path = runtime_dir.path().join(format!(
        ".watchman-{}-{nonce}.sockname.tmp",
        std::process::id()
    ));
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&temp_path)
        .with_context(|| format!("creating discovery temp file {}", temp_path.display()))?;
    let result = (|| -> anyhow::Result<()> {
        file.write_all(format!("{}\n", socket_path.display()).as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&temp_path, &discovery_path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
    result?;
    Ok(())
}

fn handle_client<S, P>(
    mut stream: S,
    state: Arc<Mutex<ProtocolState>>,
    sockname: &str,
    diagnostics: Arc<DaemonDiagnostics>,
    root_diagnostics: Arc<RootDiagnosticsSnapshot>,
    mut proxy_request: P,
) -> anyhow::Result<()>
where
    S: Read + Write,
    P: FnMut(
        &mut S,
        &Arc<Mutex<ProtocolState>>,
        &[u8],
        &[serde_json::Value],
    ) -> anyhow::Result<bool>,
{
    let session_id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
    let _cleanup = SessionCleanup {
        state: Arc::clone(&state),
        diagnostics: Arc::clone(&diagnostics),
        session_id,
    };
    let _connection = diagnostics.connection_opened();
    let mut session = ClientSession::default();
    let mut session_encoding = NegotiatedEncoding::from(Encoding::Json);
    let mut pending = Vec::new();
    loop {
        if signals::should_stop() {
            break;
        }
        let buf = match read_request(&mut stream, &mut pending)? {
            ReadRequestResult::Request(buf) => buf,
            ReadRequestResult::Idle => {
                let overloaded =
                    if let Some(mut state) = try_lock_protocol_state(&state, &diagnostics) {
                        for error in state.poll_runtime_activity() {
                            let _ = logging::write_log(logging::LogLevel::Err, &error);
                        }
                        state.drain_daemon_session_unilateral(session_id, &mut session)
                    } else {
                        false
                    };
                if overloaded {
                    let _ = logging::write_log(
                        logging::LogLevel::Err,
                        "client disconnected: session output limit reached",
                    );
                    break;
                }
                for envelope in session.poll_unilateral() {
                    write_envelope(&mut stream, session_encoding, &envelope)?;
                }
                continue;
            }
            ReadRequestResult::Closed => {
                let _ = logging::write_log(
                    logging::LogLevel::Debug,
                    "client disconnected: peer closed the connection",
                );
                break;
            }
        };
        // hint: Logic changed on both sides. Requires understanding intent of each change.
        let (encoding, request) = match decode_and_validate_request(&buf) {
            Ok(decoded) => decoded,
            Err((encoding, envelope)) => {
                // ponytail: C++ closes without response for malformed BSER; just close for BSER.
                let _ = logging::write_log(
                    logging::LogLevel::Err,
                    "client disconnected: malformed request",
                );
                if !encoding.is_bser() {
                    write_envelope(&mut stream, encoding, &envelope)?;
                }
                break;
            }
        };
        session_encoding = encoding;
        if request.first().and_then(serde_json::Value::as_str)
            == Some(crate::protocol::COMMAND_DEBUG_STATUS)
        {
            let roots = root_diagnostics.active_roots();
            let response =
                crate::protocol::debug_status_response(&request, &roots, &session, &diagnostics);
            write_envelope(&mut stream, encoding, &response)?;
            let overloaded = if let Some(mut state) = try_lock_protocol_state(&state, &diagnostics)
            {
                for error in state.poll_runtime_activity() {
                    let _ = logging::write_log(logging::LogLevel::Err, &error);
                }
                state.drain_daemon_session_unilateral(session_id, &mut session)
            } else {
                false
            };
            if overloaded {
                let _ = logging::write_log(
                    logging::LogLevel::Err,
                    "client disconnected: session output limit reached",
                );
                break;
            }
            for envelope in session.poll_unilateral() {
                write_envelope(&mut stream, encoding, &envelope)?;
            }
            continue;
        }
        if proxy_request(&mut stream, &state, &buf, &request)? {
            break;
        }
        // A cookie synchronization can wait for a stalled watcher up to the
        // request timeout. Resolve it here and perform the wait after
        // releasing the daemon-wide state lock so an unrelated healthy client
        // can still make progress.
        let prepared_sync = {
            let state = lock_protocol_state(&state, &diagnostics);
            state.plan_request_sync(&request)
        };
        let prepared_sync = prepared_sync.map(|sync| {
            let RequestSync { root, timeout } = sync;
            let result = root.sync_to_now(timeout);
            (root, timeout, result)
        });
        let response = {
            let mut state = lock_protocol_state(&state, &diagnostics);
            // Install and consume the prepared observation inside one critical
            // section so another session cannot steal it and force this one to
            // synchronize inline while holding the daemon-wide lock.
            if let Some((root, timeout, result)) = prepared_sync {
                state.set_prepared_sync(root, timeout, result);
            }
            let response = state.handle_request_for_session(&mut session, &request, sockname);
            state.reconcile_daemon_session_subscriptions(session_id, &mut session);
            state.clear_prepared_sync();
            response
        };
        let envelopes = response.envelopes();
        for envelope in envelopes {
            write_envelope(&mut stream, encoding, &envelope)?;
        }
        let overloaded = {
            let mut state = lock_protocol_state(&state, &diagnostics);
            for error in state.poll_runtime_activity() {
                let _ = logging::write_log(logging::LogLevel::Err, &error);
            }
            state.drain_daemon_session_unilateral(session_id, &mut session)
        };
        if overloaded {
            let _ = logging::write_log(
                logging::LogLevel::Err,
                "client disconnected: session output limit reached",
            );
            break;
        }
        for envelope in session.poll_unilateral() {
            write_envelope(&mut stream, encoding, &envelope)?;
        }
    }
    Ok(())
}

fn read_request(
    stream: &mut impl Read,
    pending: &mut Vec<u8>,
) -> anyhow::Result<ReadRequestResult> {
    loop {
        if let Some(request_len) = try_split_request(pending)? {
            let request = pending.drain(..request_len).collect();
            return Ok(ReadRequestResult::Request(request));
        }

        let mut chunk = [0; 4096];
        let read_len = serde_bser::frame::MAX_FRAME_BYTES
            .checked_sub(pending.len())
            .ok_or_else(|| anyhow!("request frame exceeds maximum size"))?
            .min(chunk.len());
        if read_len == 0 {
            return Err(anyhow!("request frame exceeds maximum size"));
        }
        match stream.read(&mut chunk[..read_len]) {
            Ok(0) if pending.is_empty() => return Ok(ReadRequestResult::Closed),
            Ok(0) => return Err(anyhow!("client disconnected mid-request")),
            Ok(n) => pending.extend_from_slice(&chunk[..n]),
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if pending.is_empty() {
                    return Ok(ReadRequestResult::Idle);
                }
                return Err(anyhow!("timed out while reading request"));
            }
            Err(err) => return Err(err.into()),
        }
    }
}

#[cfg(unix)]
fn proxy_connection(client: UnixStream, delegated: UnixStream) -> anyhow::Result<()> {
    set_unix_stream_read_timeout(&client, Some(PROXY_IO_TIMEOUT))?;
    set_unix_stream_write_timeout(&client, Some(PROXY_IO_TIMEOUT))?;
    set_unix_stream_read_timeout(&delegated, Some(PROXY_IO_TIMEOUT))?;
    set_unix_stream_write_timeout(&delegated, Some(PROXY_IO_TIMEOUT))?;
    client.set_nonblocking(true)?;
    delegated.set_nonblocking(true)?;

    let mut client_reader = client.try_clone()?;
    let mut client_writer = client;
    let mut delegated_reader = delegated.try_clone()?;
    let mut delegated_writer = delegated;
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

    let bridge_done = std::sync::Arc::clone(&done);
    let bridge = thread::spawn(move || -> std::io::Result<()> {
        let result = proxy_stream(&mut delegated_reader, &mut client_writer, &bridge_done);
        bridge_done.store(true, Ordering::Relaxed);
        let _ = delegated_reader.shutdown(std::net::Shutdown::Both);
        let _ = client_writer.shutdown(std::net::Shutdown::Both);
        result
    });
    let result = proxy_stream(&mut client_reader, &mut delegated_writer, &done);
    done.store(true, Ordering::Relaxed);
    let _ = client_reader.shutdown(std::net::Shutdown::Both);
    let _ = delegated_writer.shutdown(std::net::Shutdown::Both);
    bridge
        .join()
        .map_err(|_| anyhow::anyhow!("delegate proxy thread panicked"))??;
    result?;
    Ok(())
}

#[cfg(unix)]
fn is_graceful_proxy_disconnect(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::BrokenPipe
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::UnexpectedEof
            | ErrorKind::NotConnected
    )
}

#[cfg(unix)]
fn proxy_stream(
    reader: &mut UnixStream,
    writer: &mut UnixStream,
    done: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> std::io::Result<()> {
    let mut buffer = [0; 4096];
    loop {
        if signals::should_stop() || done.load(Ordering::Relaxed) {
            return Ok(());
        }
        match reader.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(read) => write_proxy_chunk(writer, &buffer[..read], done)?,
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                std::thread::sleep(std::time::Duration::from_millis(10));
                continue;
            }
            Err(err) if is_graceful_proxy_disconnect(&err) => return Ok(()),
            Err(_err) if done.load(Ordering::Relaxed) => return Ok(()),
            Err(err) => return Err(err),
        }
    }
}

#[cfg(unix)]
fn write_proxy_chunk(
    writer: &mut UnixStream,
    mut buffer: &[u8],
    done: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> std::io::Result<()> {
    while !buffer.is_empty() {
        if signals::should_stop() || done.load(Ordering::Relaxed) {
            return Ok(());
        }
        match writer.write(buffer) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    ErrorKind::WriteZero,
                    "delegate proxy write returned zero bytes",
                ));
            }
            Ok(written) => buffer = &buffer[written..],
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                std::thread::sleep(std::time::Duration::from_millis(10));
                continue;
            }
            Err(err) if is_graceful_proxy_disconnect(&err) => return Ok(()),
            Err(_err) if done.load(Ordering::Relaxed) => return Ok(()),
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

// hint: Structural and logic conflict. Both design and behavior differ.
fn decode_request(
    data: &[u8],
) -> Result<(NegotiatedEncoding, serde_json::Value), DecodeRequestError> {
    if data.starts_with(&[0, 1]) {
        let (encoding, value) =
            decode_bser_value_with_encoding(data).map_err(DecodeRequestError::Decode)?;
        return validate_request_value(encoding, value);
    }
    if data.starts_with(&[0, 2]) {
        let (encoding, value) =
            decode_bser_value_with_encoding(data).map_err(DecodeRequestError::Decode)?;
        return validate_request_value(encoding, value);
    }
    let text = std::str::from_utf8(data)
        .map_err(anyhow::Error::from)
        .map_err(DecodeRequestError::Decode)?
        .trim();
    let mut value: serde_json::Value = serde_json::from_str(text)
        .map_err(anyhow::Error::from)
        .map_err(DecodeRequestError::Decode)?;
    protocol_value::escape_reserved_keys(&mut value);
    validate_request_value(Encoding::Json.into(), value)
}

fn response_encoding_for_request_bytes(data: &[u8]) -> NegotiatedEncoding {
    match data.get(..2) {
        Some([0, 1]) => NegotiatedEncoding::from(Encoding::BserV1),
        Some([0, 2]) => {
            let capabilities = data
                .get(2..6)
                .and_then(|bytes| bytes.try_into().ok())
                .map(u32::from_le_bytes)
                .unwrap_or(0);
            NegotiatedEncoding {
                format: Encoding::BserV2,
                capabilities,
            }
        }
        _ => Encoding::Json.into(),
    }
}

fn malformed_request_error(data: &[u8], err: &DecodeRequestError) -> serde_json::Value {
    if let DecodeRequestError::Validation { message } = err {
        return command_error_response(message);
    }

    let DecodeRequestError::Decode(err) = err else {
        unreachable!();
    };
    malformed_request_decode_error(data, err)
}

fn malformed_request_decode_error(data: &[u8], err: &anyhow::Error) -> serde_json::Value {
    let message = match response_encoding_for_request_bytes(data) {
        NegotiatedEncoding {
            format: Encoding::Json,
            ..
        } => malformed_json_error_message(data, err),
        NegotiatedEncoding {
            format: Encoding::BserV1 | Encoding::BserV2,
            ..
        } => malformed_bser_error_message(err),
    };
    json!({
        "version": crate::PROTOCOL_VERSION,
        "error": message,
    })
}

fn malformed_bser_error_message(err: &anyhow::Error) -> String {
    if let Some(bser_err) = err
        .chain()
        .find_map(|cause| cause.downcast_ref::<serde_bser::Error>())
    {
        match bser_err {
            serde_bser::Error::DeInvalidStartByte { byte, .. } => {
                return format!(
                    "invalid json at position 0: invalid bser encoding type: {byte:02x}"
                );
            }
            serde_bser::Error::DeEof { expected, read } => {
                return format!(
                    "invalid json at position {read}: unexpected EOF at {read}: expected {} remaining but total document is {expected}",
                    expected.saturating_sub(*read)
                );
            }
            _ => {}
        }
    }
    format!("invalid json at position 0: {err}")
}

fn malformed_json_error_message(data: &[u8], err: &anyhow::Error) -> String {
    if let Some(json_err) = err
        .chain()
        .find_map(|cause| cause.downcast_ref::<serde_json::Error>())
    {
        let input = std::str::from_utf8(data).unwrap_or_default();
        let position = json_error_position(input, json_err);
        let rendered = json_err.to_string();
        let reason = rendered.split(" at line ").next().unwrap_or("invalid json");
        return format!("invalid json at position {position}: {reason}");
    }
    if let Some(utf8_err) = err
        .chain()
        .find_map(|cause| cause.downcast_ref::<std::str::Utf8Error>())
    {
        return format!(
            "invalid json at position {}: {}",
            utf8_err.valid_up_to(),
            utf8_err
        );
    }
    format!("invalid json at position 0: {err}")
}

fn json_error_position(input: &str, err: &serde_json::Error) -> usize {
    let line = err.line();
    let column = err.column();
    if line <= 1 {
        return column;
    }

    input
        .split_inclusive('\n')
        .take(line.saturating_sub(1))
        .map(str::len)
        .sum::<usize>()
        + column
}

type RequestValidation =
    Result<(NegotiatedEncoding, Vec<serde_json::Value>), (NegotiatedEncoding, serde_json::Value)>;

fn decode_and_validate_request(data: &[u8]) -> RequestValidation {
    let (encoding, request) = match decode_request(data) {
        Ok(decoded) => decoded,
        Err(err) => {
            let encoding = response_encoding_for_request_bytes(data);
            return Err((encoding, malformed_request_error(data, &err)));
        }
    };

    match crate::protocol::parse_untyped_request(request) {
        Ok(request) => Ok((encoding, request)),
        Err(error) => Err((encoding, error)),
    }
}

fn decode_bser_value_with_encoding(
    data: &[u8],
) -> anyhow::Result<(NegotiatedEncoding, serde_json::Value)> {
    let mut deserializer = serde_bser::de::Deserializer::new(serde_bser::de::SliceRead::new(data))?;
    let request: serde_bser::value::Value = serde::Deserialize::deserialize(&mut deserializer)?;
    let encoding = NegotiatedEncoding::bser(deserializer.version(), deserializer.capabilities())?;
    deserializer.end()?;
    let mut request = bser_value_to_json(request)?;
    protocol_value::normalize_request_text(&mut request);
    Ok((encoding, request))
}

fn validate_request_value(
    encoding: NegotiatedEncoding,
    value: serde_json::Value,
) -> Result<(NegotiatedEncoding, serde_json::Value), DecodeRequestError> {
    let serde_json::Value::Array(request) = &value else {
        return Ok((encoding, value));
    };
    if request.is_empty() {
        return Err(DecodeRequestError::Validation {
            message: "invalid command (expected an array with some elements!)".to_string(),
        });
    }
    if !request[0].is_string() {
        return Err(DecodeRequestError::Validation {
            message: "invalid command: expected element 0 to be the command name".to_string(),
        });
    }
    Ok((encoding, value))
}

fn bser_value_to_json(value: serde_bser::value::Value) -> anyhow::Result<serde_json::Value> {
    Ok(protocol_value::from_bser_value(value))
}

fn try_split_request(buffer: &[u8]) -> anyhow::Result<Option<usize>> {
    let Some(first) = buffer.first() else {
        return Ok(None);
    };
    if *first == 0 {
        return parse_bser_request_len(buffer);
    }
    let Some(newline) = buffer.iter().position(|byte| *byte == b'\n') else {
        if buffer.len() >= serde_bser::frame::MAX_FRAME_BYTES {
            return Err(anyhow!("request frame exceeds maximum size"));
        }
        return Ok(None);
    };
    let request_len = newline + 1;
    if request_len > serde_bser::frame::MAX_FRAME_BYTES {
        return Err(anyhow!("request frame exceeds maximum size"));
    }
    Ok(Some(request_len))
}

fn parse_bser_request_len(buffer: &[u8]) -> anyhow::Result<Option<usize>> {
    let Some(total_len) =
        serde_bser::frame::parse_frame_length(buffer).map_err(|error| match error {
            serde_bser::frame::FrameError::LengthOverflow
            | serde_bser::frame::FrameError::FrameTooLarge { .. } => {
                anyhow!("request frame exceeds maximum size")
            }
            error => anyhow!(error),
        })?
    else {
        return Ok(None);
    };
    if buffer.len() < total_len {
        return Ok(None);
    }
    Ok(Some(total_len))
}

#[cfg(unix)]
fn detach_stdio_to_dev_null(keep_stderr: bool) -> anyhow::Result<()> {
    let dev_null = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/null")?;
    let fd = dev_null.as_raw_fd();
    unsafe {
        if libc::dup2(fd, libc::STDIN_FILENO) == -1 || libc::dup2(fd, libc::STDOUT_FILENO) == -1 {
            return Err(std::io::Error::last_os_error()).context("failed to detach stdio");
        }
        if !keep_stderr && libc::dup2(fd, libc::STDERR_FILENO) == -1 {
            return Err(std::io::Error::last_os_error()).context("failed to detach stdio");
        }
    }
    Ok(())
}

fn write_envelope(
    stream: &mut impl Write,
    encoding: impl Into<NegotiatedEncoding>,
    envelope: &serde_json::Value,
) -> anyhow::Result<()> {
    let encoding = encoding.into();
    let mut envelope = envelope.clone();
    normalize_wire_error(&mut envelope);
    match encoding.format {
        Encoding::Json => {
            let mut restored = envelope;
            protocol_value::restore_reserved_keys(&mut restored);
            let mut text = serde_json::to_vec(&restored)?;
            text.push(b'\n');
            stream.write_all(&text)?;
        }
        Encoding::BserV1 => {
            let envelope = bser_response_with_byte_sockname(&envelope);
            let bytes = serde_bser::ser::serialize_with_options(
                Vec::new(),
                protocol_value::ByteAware(&envelope),
                serde_bser::ser::SerializerOptions::v1(),
            )?;
            stream.write_all(&bytes)?;
        }
        Encoding::BserV2 => {
            let envelope = bser_response_with_byte_sockname(&envelope);
            let options = if envelope.get("error").is_some() {
                serde_bser::ser::SerializerOptions::v2_error(encoding.capabilities)
            } else {
                serde_bser::ser::SerializerOptions::v2(encoding.capabilities)
            };
            let bytes = serde_bser::ser::serialize_with_options(
                Vec::new(),
                protocol_value::ByteAware(&envelope),
                options,
            )?;
            stream.write_all(&bytes)?;
        }
    }
    Ok(())
}

/// Translate the internal Rust error context to the pinned Watchman wire
/// wording. Protocol handlers retain their typed error strings for logs and
/// direct Rust callers; only the daemon serialization boundary applies these
/// exact compatibility mappings.
fn normalize_wire_error(envelope: &mut serde_json::Value) {
    let Some(error) = envelope.get("error").and_then(serde_json::Value::as_str) else {
        return;
    };
    let Some(message) = pinned_wire_error_message(error) else {
        return;
    };
    if let Some(object) = envelope.as_object_mut() {
        object.insert("error".to_string(), serde_json::Value::String(message));
    }
}

fn pinned_wire_error_message(error: &str) -> Option<String> {
    const COMMAND_ERROR_PREFIX: &str =
        "watchman::CommandValidationError: failed to validate command: ";
    const QUERY_ERROR_PREFIX: &str = "watchman::QueryParseError: failed to parse query: ";
    const ROOT_ERROR_PREFIX: &str = "watchman::RootResolveError: failed to resolve root: ";
    const REQUIRED_CAPABILITIES_PREFIX: &str = "client required capabilities [";
    const REQUIRED_CAPABILITIES_SUFFIX: &str = "] not supported by this server";

    if let Some(message) = error.strip_prefix(COMMAND_ERROR_PREFIX) {
        return message
            .starts_with("unknown command ")
            .then(|| message.to_string());
    }

    if let Some(message) = error.strip_prefix(QUERY_ERROR_PREFIX) {
        return Some(if message.starts_with("failed to parse query:") {
            message.to_string()
        } else {
            format!("failed to parse query: {message}")
        });
    }

    if let Some(message) = error.strip_prefix(ROOT_ERROR_PREFIX) {
        let (root, detail) = message.split_once(": failed to resolve root: ")?;
        if root.starts_with("unable to resolve root ")
            && detail.starts_with("directory ")
            && detail.ends_with(" is not watched")
        {
            return Some(format!("{root}: {detail}"));
        }
    }

    let capabilities = error.strip_prefix(REQUIRED_CAPABILITIES_PREFIX)?;
    let capabilities = capabilities.strip_suffix(REQUIRED_CAPABILITIES_SUFFIX)?;
    let first_capability = capabilities.split(", ").next()?;
    Some(format!(
        "client required capability `{first_capability}` is not supported by this server"
    ))
}

/// Watchman's BSER `get-sockname` response carries the socket path as a byte
/// string even when that path is valid UTF-8. JSON responses retain text.
fn bser_response_with_byte_sockname(envelope: &serde_json::Value) -> serde_json::Value {
    let mut envelope = envelope.clone();
    let Some(sockname) = envelope
        .get("sockname")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
    else {
        return envelope;
    };
    if let Some(object) = envelope.as_object_mut() {
        object.insert(
            "sockname".to_string(),
            protocol_value::byte_string_value(sockname.as_bytes()),
        );
    }
    envelope
}

fn command_error_response(message: &str) -> serde_json::Value {
    json!({
        "version": crate::PROTOCOL_VERSION,
        "error": format!("watchman::CommandValidationError: failed to validate command: {message}")
    })
}

#[derive(Debug)]
enum DecodeRequestError {
    Validation { message: String },
    Decode(anyhow::Error),
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use std::io::{Cursor, Error, ErrorKind, Read};
    #[cfg(unix)]
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    #[cfg(unix)]
    use std::path::PathBuf;

    #[cfg(unix)]
    use std::os::unix::net::UnixStream;
    #[cfg(unix)]
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    #[cfg(unix)]
    use super::{
        Args, PROXY_IO_TIMEOUT, SocketPermissions, configure_socket_file, default_logfile_path,
        proxy_connection, select_statefile, set_unix_stream_read_timeout,
        set_unix_stream_write_timeout,
    };
    use super::{
        DaemonDiagnostics, Encoding, NegotiatedEncoding, RootDiagnosticsSnapshot, SessionCleanup,
        bser_value_to_json, decode_and_validate_request, decode_request, handle_client,
        malformed_request_error, parse_bser_request_len, read_request, try_split_request,
        write_envelope,
    };
    use crate::protocol::ProtocolState;
    use crate::session::ClientSession;
    #[cfg(unix)]
    use crate::socket_perms::{DirectoryHandle, SockAccess};
    use crate::test_support::decode_hex_fixture;
    use serde_bser::frame::MAX_FRAME_BYTES;
    use serde_json::json;

    fn diagnostics_for(
        state: &Arc<Mutex<ProtocolState>>,
    ) -> (Arc<DaemonDiagnostics>, Arc<RootDiagnosticsSnapshot>) {
        let state = state.lock().unwrap_or_else(|err| err.into_inner());
        (
            state.daemon_diagnostics(),
            state.root_diagnostics_snapshot(),
        )
    }

    #[test]
    fn splits_json_requests_on_newline() {
        assert_eq!(try_split_request(b"[\"get-pid\"]\nrest").unwrap(), Some(12));
    }

    #[cfg(unix)]
    #[test]
    fn statefile_selection_uses_listener_specific_defaults_and_flag_precedence() {
        let default_listener = super::default_socket_path();
        let custom_listener = PathBuf::from("/tmp/watchman-tests/custom.sock");
        let explicit_statefile = PathBuf::from("/tmp/watchman-tests/explicit.state");

        let args = |unix_listener_path, statefile, no_save_state| Args {
            foreground: true,
            inetd: false,
            no_site_spawner: false,
            unix_listener_path,
            named_pipe_path: None,
            logfile: None,
            log_level: None,
            verbose: false,
            statefile,
            no_save_state,
            pidfile: None,
        };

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

    #[cfg(unix)]
    #[test]
    fn default_logfile_avoids_statefile_and_listener_rotation_collisions() {
        let args = |unix_listener_path, statefile, no_save_state| Args {
            foreground: false,
            inetd: false,
            no_site_spawner: false,
            unix_listener_path,
            named_pipe_path: None,
            logfile: None,
            log_level: None,
            verbose: false,
            statefile,
            no_save_state,
            pidfile: None,
        };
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
                listener.clone(),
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

    #[test]
    fn waits_for_complete_bser_v1_frame() {
        let request = [json!("version"), json!({"required": ["bser-v2"]})];
        let mut frame = serde_bser::serialize_v1(Vec::new(), &request).unwrap();
        let truncated = frame.split_off(frame.len() - 1);

        assert_eq!(try_split_request(&frame).unwrap(), None);

        frame.extend_from_slice(&truncated);
        assert_eq!(try_split_request(&frame).unwrap(), Some(frame.len()));
    }

    #[test]
    fn daemon_framing_replays_fragmented_and_coalesced_protocol_corpus_frames() {
        let success = decode_hex_fixture(include_str!(
            "../../../tests/protocol-corpus/success-envelope.hex"
        ));
        let error = decode_hex_fixture(include_str!(
            "../../../tests/protocol-corpus/error-envelope.hex"
        ));

        for split_at in 0..success.len() {
            assert_eq!(try_split_request(&success[..split_at]).unwrap(), None);
        }
        assert_eq!(try_split_request(&success).unwrap(), Some(success.len()));

        let mut coalesced = success;
        coalesced.extend_from_slice(&error);
        assert_eq!(
            try_split_request(&coalesced).unwrap(),
            Some(coalesced.len() - error.len())
        );
    }

    #[test]
    fn daemon_rejects_malformed_protocol_corpus_values_after_framing() {
        for fixture in [
            include_str!("../../../tests/protocol-corpus/malformed-negative-nested-length.hex"),
            include_str!("../../../tests/protocol-corpus/malformed-payload-boundary.hex"),
        ] {
            let frame = decode_hex_fixture(fixture);
            assert_eq!(try_split_request(&frame).unwrap(), Some(frame.len()));
            assert!(decode_request(&frame).is_err());
        }
    }

    #[test]
    fn decodes_independently_encoded_bser_v1_request() {
        let frame = b"\x00\x01\x05\x0d\x00\x00\x00\x00\x03\x01\x02\x03\x07get-pid";

        let (encoding, decoded) = decode_request(frame).unwrap();

        assert!(matches!(encoding.format, super::Encoding::BserV1));
        assert_eq!(decoded, json!(["get-pid"]));
        assert_eq!(encoding.capabilities, 0);
    }

    #[test]
    fn rejects_non_array_json_requests_with_upstream_validation_message() {
        let (encoding, response) =
            decode_and_validate_request(br#"{"command":"version"}"#).unwrap_err();

        assert!(matches!(encoding.format, Encoding::Json));
        assert_eq!(
            response["error"],
            "watchman::CommandValidationError: failed to validate command: invalid command (expected an array with some elements!)"
        );
    }

    #[test]
    fn rejects_empty_array_requests_with_upstream_validation_message() {
        let err = decode_request(br#"[]"#).unwrap_err();

        match err {
            super::DecodeRequestError::Validation { message } => {
                assert_eq!(
                    message,
                    "invalid command (expected an array with some elements!)"
                );
            }
            super::DecodeRequestError::Decode(err) => {
                panic!("expected validation error, got decode error: {err}")
            }
        }
    }

    #[test]
    fn rejects_non_string_command_name_with_upstream_validation_message() {
        let err = decode_request(br#"[1, "version"]"#).unwrap_err();

        match err {
            super::DecodeRequestError::Validation { message } => {
                assert_eq!(
                    message,
                    "invalid command: expected element 0 to be the command name"
                );
            }
            super::DecodeRequestError::Decode(err) => {
                panic!("expected validation error, got decode error: {err}")
            }
        }
    }

    #[test]
    fn rejects_non_array_bser_v1_requests_with_upstream_validation_message() {
        let frame = serde_bser::serialize_v1(Vec::new(), json!({"command":"version"})).unwrap();
        let (encoding, response) = decode_and_validate_request(&frame).unwrap_err();

        assert!(matches!(encoding.format, Encoding::BserV1));
        assert_eq!(
            response["error"],
            "watchman::CommandValidationError: failed to validate command: invalid command (expected an array with some elements!)"
        );
    }

    #[test]
    fn parses_bser_lengths_as_little_endian() {
        let frame = [0, 2, 0, 0, 0, 0, super::BSER_INT32, 1, 0, 0, 0, b'x'];
        assert_eq!(parse_bser_request_len(&frame).unwrap(), Some(frame.len()));
    }

    #[test]
    fn accepts_exactly_maximum_sized_json_frame() {
        let mut frame = vec![b'x'; MAX_FRAME_BYTES - 1];
        frame.push(b'\n');

        assert_eq!(try_split_request(&frame).unwrap(), Some(frame.len()));
    }

    #[test]
    fn rejects_oversized_json_frame() {
        let mut frame = vec![b'x'; MAX_FRAME_BYTES];
        frame.push(b'\n');

        assert!(try_split_request(&frame).is_err());
    }

    #[test]
    fn accepts_exactly_maximum_sized_bser_v1_frame() {
        let mut frame = bser_frame_prefix(1, (MAX_FRAME_BYTES - 7) as i32);
        frame.resize(MAX_FRAME_BYTES, 0);

        assert_eq!(parse_bser_request_len(&frame).unwrap(), Some(frame.len()));
    }

    #[test]
    fn rejects_oversized_bser_v1_declaration() {
        let frame = bser_frame_prefix(1, (MAX_FRAME_BYTES - 7 + 1) as i32);

        assert!(parse_bser_request_len(&frame).is_err());
    }

    #[test]
    fn accepts_exactly_maximum_sized_bser_v2_frame() {
        let mut frame = bser_frame_prefix(2, (MAX_FRAME_BYTES - 11) as i32);
        frame.resize(MAX_FRAME_BYTES, 0);

        assert_eq!(parse_bser_request_len(&frame).unwrap(), Some(frame.len()));
    }

    #[test]
    fn rejects_oversized_bser_v2_declaration() {
        let frame = bser_frame_prefix(2, (MAX_FRAME_BYTES - 11 + 1) as i32);

        assert!(parse_bser_request_len(&frame).is_err());
    }

    #[test]
    fn rejects_malformed_bser_length_declaration() {
        let frame = [0, 2, 0, 0, 0, 0, 0xff];

        assert!(parse_bser_request_len(&frame).is_err());
    }

    #[test]
    fn rejects_overflowing_bser_length_declaration() {
        let mut frame = vec![0, 2, 0, 0, 0, 0, super::BSER_INT64];
        frame.extend_from_slice(&i64::MAX.to_le_bytes());

        assert!(parse_bser_request_len(&frame).is_err());
    }

    #[test]
    fn rejects_oversized_incomplete_bser_frame() {
        let frame = [
            0,
            2,
            0,
            0,
            0,
            0,
            super::BSER_INT64,
            0xff,
            0xff,
            0xff,
            0xff,
            0xff,
            0xff,
            0xff,
            0x7f,
        ];
        assert!(parse_bser_request_len(&frame).is_err());
    }

    fn bser_frame_prefix(version: u8, payload_len: i32) -> Vec<u8> {
        let mut frame = match version {
            1 => vec![0, 1, super::BSER_INT32],
            2 => vec![0, 2, 0, 0, 0, 0, super::BSER_INT32],
            _ => panic!("unsupported BSER version: {version}"),
        };
        frame.extend_from_slice(&payload_len.to_le_bytes());
        frame
    }

    #[test]
    fn read_request_distinguishes_clean_disconnect_from_idle_timeout() {
        let mut pending = Vec::new();
        let closed = read_request(&mut Cursor::new(Vec::<u8>::new()), &mut pending).unwrap();
        assert!(matches!(closed, super::ReadRequestResult::Closed));

        struct TimeoutReader;

        impl Read for TimeoutReader {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                Err(Error::new(ErrorKind::TimedOut, "timed out"))
            }
        }

        let idle = read_request(&mut TimeoutReader, &mut pending).unwrap();
        assert!(matches!(idle, super::ReadRequestResult::Idle));
    }

    #[test]
    fn read_request_stops_when_a_partial_peer_makes_no_progress() {
        let mut pending = vec![0, 1];

        struct TimeoutReader;

        impl Read for TimeoutReader {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                Err(Error::new(ErrorKind::TimedOut, "timed out"))
            }
        }

        let error = read_request(&mut TimeoutReader, &mut pending).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("timed out while reading request")
        );
    }

    #[test]
    fn malformed_peer_does_not_poison_the_daemon_state() {
        let state = Arc::new(Mutex::new(ProtocolState::default()));
        let (diagnostics, root_diagnostics) = diagnostics_for(&state);
        let mut malformed = vec![0, 1, super::BSER_INT64];
        malformed.extend_from_slice(&i64::MAX.to_le_bytes());
        let error = handle_client(
            Cursor::new(malformed),
            Arc::clone(&state),
            "/tmp/sock",
            Arc::clone(&diagnostics),
            Arc::clone(&root_diagnostics),
            |_stream, _state, _request_bytes, _request| Ok(false),
        )
        .unwrap_err();
        assert!(error.to_string().contains("exceeds maximum"));

        let mut valid = Cursor::new(b"[\"get-pid\"]\n".to_vec());
        handle_client(
            &mut valid,
            state,
            "/tmp/sock",
            diagnostics,
            root_diagnostics,
            |_stream, _state, _request_bytes, _request| Ok(false),
        )
        .expect("a later client should still be served");
        assert!(!valid.into_inner().is_empty());
    }

    #[test]
    fn stalled_synchronization_does_not_block_an_independent_client() {
        let root = std::env::temp_dir().join(format!(
            "watchman-stalled-sync-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time after epoch")
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create root");
        std::fs::write(root.join(".watchmanconfig"), b"{}\n").expect("write root marker");

        let state = Arc::new(Mutex::new(ProtocolState::default()));
        state
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .handle_request(&[json!("watch-project"), json!(root)], "/tmp/sock");
        let (diagnostics, root_diagnostics) = diagnostics_for(&state);
        let watched = state
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .roots_for_test()
            .resolve_exact(&root)
            .expect("resolve watched root")
            .expect("root should be watched")
            .root;
        // The watcher never observes the request cookie, so the sync below
        // runs until its deadline.
        watched.install_silent_backend_for_test();

        let stalled_state = Arc::clone(&state);
        let stalled_diagnostics = Arc::clone(&diagnostics);
        let stalled_root_diagnostics = Arc::clone(&root_diagnostics);
        let stalled_root = root.clone();
        let stalled = std::thread::spawn(move || {
            let mut payload = serde_json::to_vec(&json!([
                "query",
                stalled_root,
                {"fields": ["name"], "sync_timeout": 1200}
            ]))
            .expect("encode stalled request");
            payload.push(b'\n');
            let mut stream = Cursor::new(payload);
            handle_client(
                &mut stream,
                stalled_state,
                "/tmp/sock",
                stalled_diagnostics,
                stalled_root_diagnostics,
                |_stream, _state, _bytes, _request| Ok(false),
            )
            .expect("stalled client request should finish");
            String::from_utf8(stream.into_inner()).expect("stalled response utf8")
        });

        // Wait until the stalled client has actually created its cookie file
        // so the healthy request below races the synchronization wait rather
        // than the stalled client's startup.
        let saw_cookie = (0..400).any(|_| {
            let found = std::fs::read_dir(&root)
                .map(|entries| {
                    entries.flatten().any(|entry| {
                        entry
                            .file_name()
                            .to_string_lossy()
                            .starts_with(".watchman-cookie-")
                    })
                })
                .unwrap_or(false);
            if !found {
                std::thread::sleep(Duration::from_millis(5));
            }
            found
        });
        assert!(saw_cookie, "stalled client never created a cookie file");

        let start = std::time::Instant::now();
        let mut healthy = Cursor::new(b"[\"get-pid\"]\n".to_vec());
        handle_client(
            &mut healthy,
            Arc::clone(&state),
            "/tmp/sock",
            Arc::clone(&diagnostics),
            Arc::clone(&root_diagnostics),
            |_stream, _state, _bytes, _request| Ok(false),
        )
        .expect("healthy client should be served");
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(600),
            "healthy client was blocked for {elapsed:?} by a stalled synchronization"
        );
        let response = String::from_utf8(healthy.into_inner()).expect("utf8 response");
        assert!(response.contains("\"pid\""), "healthy response: {response}");

        let stalled_response = stalled.join().expect("stalled client thread should finish");
        assert!(
            stalled_response.contains("timed out waiting for cookie"),
            "stalled synchronization must report its timeout: {stalled_response}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn writes_bser_v1_responses_with_v1_header() {
        let mut output = Vec::new();
        let expected = json!({"version": crate::PROTOCOL_VERSION, "pid": 1});
        write_envelope(&mut output, Encoding::BserV1, &expected).unwrap();
        assert_eq!(&output[..3], &[0, 1, super::BSER_INT32]);

        let decoded: serde_bser::value::Value = serde_bser::from_slice(&output).unwrap();
        let decoded = bser_value_to_json(decoded).unwrap();
        assert_eq!(decoded["pid"], json!(1));
        assert_eq!(
            crate::protocol_value::as_byte_string(&decoded["version"]),
            Some(crate::PROTOCOL_VERSION.as_bytes().to_vec()),
            "BSER v1 must write strings as byte strings: {decoded:?}"
        );
    }

    #[test]
    fn writes_bser_v2_responses_with_text_for_valid_utf8_values() {
        let mut output = Vec::new();
        let expected =
            json!({"version": crate::PROTOCOL_VERSION, "config": {"ignore_dirs": ["build"]}});
        write_envelope(&mut output, Encoding::BserV2, &expected).unwrap();

        let decoded: serde_bser::value::Value = serde_bser::from_slice(&output).unwrap();
        let serde_bser::value::Value::Object(decoded) = decoded else {
            panic!("expected object response");
        };
        let serde_bser::value::Value::Object(config) = &decoded["config"] else {
            panic!("expected config object");
        };
        let serde_bser::value::Value::Array(ignore_dirs) = &config["ignore_dirs"] else {
            panic!("expected ignore_dirs array");
        };
        assert_eq!(
            ignore_dirs[0],
            serde_bser::value::Value::Utf8String("build".into())
        );
    }

    #[test]
    fn writes_bser_v2_query_clock_as_text() {
        let mut output = Vec::new();
        let expected = json!({"clock": "c:1:2:3", "files": ["file"]});
        write_envelope(&mut output, Encoding::BserV2, &expected).unwrap();

        let decoded: serde_bser::value::Value = serde_bser::from_slice(&output).unwrap();
        let serde_bser::value::Value::Object(decoded) = decoded else {
            panic!("expected object response");
        };
        let serde_bser::value::Value::Array(files) = &decoded["files"] else {
            panic!("expected files array");
        };
        assert_eq!(
            files[0],
            serde_bser::value::Value::Utf8String("file".into())
        );
    }

    fn read_wire_int(data: &[u8], cursor: &mut usize) -> i64 {
        let opcode = data[*cursor];
        *cursor += 1;
        match opcode {
            super::BSER_INT8 => {
                let value = data[*cursor] as i8 as i64;
                *cursor += 1;
                value
            }
            super::BSER_INT16 => {
                let end = *cursor + 2;
                let value = i16::from_le_bytes(data[*cursor..end].try_into().unwrap()) as i64;
                *cursor = end;
                value
            }
            super::BSER_INT32 => {
                let end = *cursor + 4;
                let value = i32::from_le_bytes(data[*cursor..end].try_into().unwrap()) as i64;
                *cursor = end;
                value
            }
            super::BSER_INT64 => {
                let end = *cursor + 8;
                let value = i64::from_le_bytes(data[*cursor..end].try_into().unwrap());
                *cursor = end;
                value
            }
            opcode => panic!("unexpected integer opcode {opcode:#x}"),
        }
    }

    fn collect_string_opcodes(data: &[u8]) -> Vec<u8> {
        fn visit(data: &[u8], cursor: &mut usize, strings: &mut Vec<u8>) {
            let opcode = data[*cursor];
            *cursor += 1;
            match opcode {
                0x00 => {
                    let count = read_wire_int(data, cursor);
                    for _ in 0..count {
                        visit(data, cursor, strings);
                    }
                }
                0x01 => {
                    let count = read_wire_int(data, cursor);
                    for _ in 0..count {
                        visit_string(data, cursor, strings);
                        visit(data, cursor, strings);
                    }
                }
                0x02 | 0x0d => {
                    *cursor -= 1;
                    visit_string(data, cursor, strings);
                }
                0x03 => *cursor += 1,
                0x04 => *cursor += 2,
                0x05 => *cursor += 4,
                0x06 | 0x07 => *cursor += 8,
                0x08..=0x0a => {}
                0x0b => panic!("templates are not used by this envelope fixture"),
                opcode => panic!("unexpected BSER opcode {opcode:#x}"),
            }
        }

        fn visit_string(data: &[u8], cursor: &mut usize, strings: &mut Vec<u8>) {
            let opcode = data[*cursor];
            assert!(matches!(opcode, 0x02 | 0x0d));
            strings.push(opcode);
            *cursor += 1;
            let len = read_wire_int(data, cursor) as usize;
            *cursor += len;
        }

        let mut cursor = if data[1] == 1 {
            7
        } else {
            let mut cursor = 6;
            let _ = read_wire_int(data, &mut cursor);
            cursor
        };
        let mut strings = Vec::new();
        visit(data, &mut cursor, &mut strings);
        assert_eq!(cursor, data.len(), "invalid wire fixture: {data:?}");
        strings
    }

    #[test]
    fn retains_wire_negotiation_for_success_error_and_unilateral_envelopes() {
        let envelopes = [
            json!({"version": "0.1.0"}),
            json!({"error": "bad request"}),
            json!({"subscription": "sub", "unilateral": true}),
        ];

        for envelope in envelopes {
            let mut output = Vec::new();
            write_envelope(&mut output, Encoding::BserV1, &envelope).unwrap();
            assert_eq!(&output[..2], &[0, 1]);
            assert!(
                collect_string_opcodes(&output)
                    .into_iter()
                    .all(|opcode| opcode == 0x02),
                "v1 envelope used a non-byte string opcode: {output:?}"
            );
        }

        let mut success = Vec::new();
        write_envelope(
            &mut success,
            NegotiatedEncoding::bser(2, 2).unwrap(),
            &json!({"version": "0.1.0"}),
        )
        .unwrap();
        assert_eq!(&success[..6], &[0, 2, 2, 0, 0, 0]);
        assert_eq!(collect_string_opcodes(&success), vec![0x02, 0x0d]);

        let mut error = Vec::new();
        write_envelope(
            &mut error,
            NegotiatedEncoding::bser(2, 2).unwrap(),
            &json!({"error": "bad request"}),
        )
        .unwrap();
        assert_eq!(&error[..6], &[0, 2, 2, 0, 0, 0]);
        assert_eq!(collect_string_opcodes(&error), vec![0x02, 0x02]);

        let mut unilateral = Vec::new();
        write_envelope(
            &mut unilateral,
            NegotiatedEncoding::bser(2, 2).unwrap(),
            &json!({"subscription": "sub", "unilateral": true}),
        )
        .unwrap();
        assert_eq!(collect_string_opcodes(&unilateral), vec![0x02, 0x0d, 0x02]);
    }

    #[test]
    fn formats_pinned_protocol_errors_only_at_the_wire_boundary() {
        let cases = [
            (
                "watchman::CommandValidationError: failed to validate command: unknown command unknown-command",
                "unknown command unknown-command",
            ),
            (
                "watchman::QueryParseError: failed to parse query: unknown field name 'unknown_field'",
                "failed to parse query: unknown field name 'unknown_field'",
            ),
            (
                "watchman::RootResolveError: failed to resolve root: unable to resolve root /tmp/root/nested: failed to resolve root: directory /tmp/root/nested is not watched",
                "unable to resolve root /tmp/root/nested: directory /tmp/root/nested is not watched",
            ),
            (
                "client required capabilities [cmd-unknown-capability, other-capability] not supported by this server",
                "client required capability `cmd-unknown-capability` is not supported by this server",
            ),
            ("bad request", "bad request"),
        ];

        for (internal, expected) in cases {
            let mut output = Vec::new();
            write_envelope(&mut output, Encoding::Json, &json!({"error": internal})).unwrap();
            let response: serde_json::Value = serde_json::from_slice(&output).unwrap();
            assert_eq!(response["error"], expected);
        }
    }

    #[test]
    fn response_encoding_reads_v2_capabilities_from_request_header() {
        let request = [0, 2, 3, 0, 0, 0, super::BSER_INT8, 0];
        let encoding = super::response_encoding_for_request_bytes(&request);
        assert_eq!(encoding.format, Encoding::BserV2);
        assert_eq!(encoding.capabilities, 3);
    }

    #[test]
    fn negotiated_encoding_rejects_unsupported_versions_without_panicking() {
        let error = NegotiatedEncoding::bser(3, 0).unwrap_err();
        assert_eq!(error.to_string(), "unsupported BSER version: 3");
    }

    #[test]
    fn session_cleanup_clears_daemon_subscription_tracking_on_drop() {
        let root = std::env::temp_dir().join(format!(
            "watchman-daemon-cleanup-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();
        // Daemon registration canonicalizes roots, so compare against the
        // canonical fixture path on platforms where the temp dir is a symlink.
        let root = std::fs::canonicalize(&root).unwrap();

        let state = Arc::new(Mutex::new(ProtocolState::default()));
        let mut session = ClientSession::default();
        {
            let mut locked = state.lock().unwrap();
            let _ = locked.handle_request_for_session(
                &mut session,
                &[json!("watch-project"), json!(root)],
                "/tmp/sock",
            );
            let _ = locked.handle_request_for_session(
                &mut session,
                &[
                    json!("subscribe"),
                    json!(root),
                    json!("daemon_sub"),
                    json!({"fields": ["name"]}),
                ],
                "/tmp/sock",
            );
            locked.sync_daemon_session_subscriptions(1, &session);
            assert!(locked.has_daemon_subscription_root_for_test(&root));
        }

        let diagnostics = diagnostics_for(&state).0;
        let cleanup = SessionCleanup {
            state: Arc::clone(&state),
            diagnostics,
            session_id: 1,
        };
        drop(cleanup);

        assert!(
            !state
                .lock()
                .unwrap()
                .has_daemon_subscription_root_for_test(&root)
        );
    }

    #[test]
    fn session_cleanup_clears_daemon_asserted_states_on_drop() {
        let root = std::env::temp_dir().join(format!(
            "watchman-daemon-asserted-state-cleanup-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".watchmanconfig"), b"{}\n").unwrap();

        let state = Arc::new(Mutex::new(ProtocolState::default()));
        let mut session = ClientSession::default();
        {
            let mut locked = state.lock().unwrap();
            let _ = locked.handle_request_for_session(
                &mut session,
                &[json!("watch-project"), json!(root)],
                "/tmp/sock",
            );
            let entered = locked.handle_request_for_session(
                &mut session,
                &[json!("state-enter"), json!(root), json!({"name": "busy"})],
                "/tmp/sock",
            );
            assert_eq!(entered.envelopes()[0]["state-enter"], json!("busy"));
            locked.reconcile_daemon_session_subscriptions(1, &mut session);
            let asserted = locked.handle_request(
                &[json!("debug-get-asserted-states"), json!(root)],
                "/tmp/sock",
            );
            assert_eq!(asserted[0]["states"], json!(["busy", "busy"]));
        }

        let diagnostics = diagnostics_for(&state).0;
        let cleanup = SessionCleanup {
            state: Arc::clone(&state),
            diagnostics,
            session_id: 1,
        };
        drop(cleanup);

        let asserted = state.lock().unwrap().handle_request(
            &[json!("debug-get-asserted-states"), json!(root)],
            "/tmp/sock",
        );
        assert_eq!(asserted[0]["states"], json!([]));
    }

    #[cfg(unix)]
    #[test]
    fn proxy_connection_exits_when_one_side_closes() {
        crate::signals::reset_stop_state_for_test();
        let (client_handler, client_peer) = UnixStream::pair().unwrap();
        let (delegated_handler, delegated_peer) = UnixStream::pair().unwrap();
        let (tx, rx) = mpsc::channel();

        let thread = std::thread::spawn(move || {
            let result = proxy_connection(client_handler, delegated_handler);
            tx.send(result.map(|_| ())).unwrap();
        });

        drop(client_peer);
        let result = rx
            .recv_timeout(Duration::from_secs(1))
            .expect("proxy connection should exit after peer close");
        assert!(result.is_ok(), "{result:?}");

        drop(delegated_peer);
        thread.join().unwrap();
        crate::signals::reset_stop_state_for_test();
    }

    #[cfg(unix)]
    #[test]
    fn proxy_connection_exits_when_delegated_side_closes() {
        crate::signals::reset_stop_state_for_test();
        let (client_handler, client_peer) = UnixStream::pair().unwrap();
        let (delegated_handler, delegated_peer) = UnixStream::pair().unwrap();
        let (tx, rx) = mpsc::channel();

        let thread = std::thread::spawn(move || {
            let result = proxy_connection(client_handler, delegated_handler);
            tx.send(result.map(|_| ())).unwrap();
        });

        drop(delegated_peer);
        let result = rx
            .recv_timeout(Duration::from_secs(1))
            .expect("proxy connection should exit after delegated peer close");
        assert!(result.is_ok(), "{result:?}");

        drop(client_peer);
        thread.join().unwrap();
        crate::signals::reset_stop_state_for_test();
    }

    #[cfg(unix)]
    #[test]
    fn socket_timeout_setup_tolerates_closed_peer_but_rejects_zero_duration() {
        let (stream, peer) = UnixStream::pair().unwrap();
        drop(peer);
        set_unix_stream_read_timeout(&stream, Some(PROXY_IO_TIMEOUT))
            .expect("a closed peer should not fail read timeout setup");
        set_unix_stream_write_timeout(&stream, None)
            .expect("a closed peer should not fail write timeout setup");

        let (stream, _peer) = UnixStream::pair().unwrap();
        let err = set_unix_stream_read_timeout(&stream, Some(Duration::ZERO))
            .expect_err("a zero duration is not a valid timeout");
        assert!(err.to_string().contains("0 duration"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn configure_socket_file_enforces_owner_only_permissions() {
        // Abbreviated name keeps the path under Darwin's SUN_LEN.
        let socket_path = std::env::temp_dir().join(format!(
            "wm-cfg-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_file(&socket_path);

        let listener = std::os::unix::net::UnixListener::bind(&socket_path).unwrap();
        std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o666)).unwrap();
        let permissions = SocketPermissions {
            access: SockAccess::default(),
            directory: DirectoryHandle::open(socket_path.parent().unwrap()).unwrap(),
        };

        configure_socket_file(&socket_path, &socket_path, &permissions)
            .expect("socket configuration should restore owner-only permissions");
        assert_eq!(
            std::fs::metadata(&socket_path).unwrap().mode() & 0o777,
            0o600
        );

        drop(listener);
        let _ = std::fs::remove_file(&socket_path);
    }

    #[test]
    fn decode_request_preserves_non_array_json_for_shape_validation() {
        let (encoding, decoded) = decode_request(br#"{"not":"an array"}"#).unwrap();

        assert!(matches!(encoding.format, super::Encoding::Json));
        let err = crate::protocol::parse_untyped_request(decoded).unwrap_err();
        assert_eq!(
            err["error"],
            "watchman::CommandValidationError: failed to validate command: invalid command (expected an array with some elements!)"
        );
    }

    #[test]
    fn malformed_request_error_uses_structured_json_shape() {
        let err = decode_request(br#"{"#).unwrap_err();
        let response = malformed_request_error(br#"{"#, &err);
        assert_eq!(response["version"], crate::PROTOCOL_VERSION);
        assert_eq!(
            response["error"],
            "invalid json at position 1: EOF while parsing an object"
        );
    }

    #[test]
    fn decode_and_validate_request_returns_error_envelope_for_malformed_json() {
        let (encoding, response) = decode_and_validate_request(br#"{"#).unwrap_err();
        assert!(matches!(encoding.format, Encoding::Json));
        assert_eq!(response["version"], crate::PROTOCOL_VERSION);
        assert_eq!(
            response["error"],
            "invalid json at position 1: EOF while parsing an object"
        );
    }

    #[test]
    fn decode_and_validate_request_returns_error_envelope_for_malformed_bser() {
        let bad_bser = [0, 2, 0, 0, 0, 0, super::BSER_INT8, 1, 0xff];
        let (encoding, response) = decode_and_validate_request(&bad_bser).unwrap_err();
        assert!(matches!(encoding.format, Encoding::BserV2));
        assert_eq!(response["version"], crate::PROTOCOL_VERSION);
        assert_eq!(
            response["error"],
            "invalid json at position 0: invalid bser encoding type: ff"
        );
    }

    #[cfg(unix)]
    #[test]
    fn malformed_bser_v1_closes_without_response() {
        let response = daemon_response_bytes(&[0, 1, super::BSER_INT8, 1, 0xff]);
        assert!(
            response.is_empty(),
            "malformed BSER v1 should produce no response, got {} bytes",
            response.len()
        );
    }

    #[cfg(unix)]
    #[test]
    fn malformed_bser_v2_closes_without_response() {
        let response = daemon_response_bytes(&[0, 2, 0, 0, 0, 0, super::BSER_INT8, 1, 0xff]);
        assert!(
            response.is_empty(),
            "malformed BSER v2 should produce no response, got {} bytes",
            response.len()
        );
    }

    #[cfg(unix)]
    fn daemon_response_bytes(request: &[u8]) -> Vec<u8> {
        let mut output = Vec::new();
        let (encoding, envelope) = match decode_and_validate_request(request) {
            Ok((encoding, request)) => {
                let mut state = ProtocolState::default();
                let envelope = state
                    .handle_request(&request, "/tmp/sock")
                    .into_iter()
                    .next()
                    .expect("request should produce a response");
                (encoding, envelope)
            }
            Err((encoding, error)) => {
                // Malformed BSER: close without response (matches C++ behavior).
                if matches!(encoding.format, Encoding::BserV1 | Encoding::BserV2) {
                    return output;
                }
                (encoding, error)
            }
        };
        write_envelope(&mut output, encoding, &envelope).unwrap();
        output
    }
}

#[cfg(unix)]
pub(crate) fn cleanup_runtime_artifacts(
    socket_path: &std::path::Path,
    pidfile_path: Option<&std::path::Path>,
    remove_socket_path: bool,
) {
    if remove_socket_path {
        let _ = std::fs::remove_file(socket_path);
    }
    let discovery_path = discovery_file_path();
    if discovery_path.is_file() {
        if let Ok(published) = read_discovery_socket_path() {
            if published == socket_path {
                let _ = std::fs::remove_file(discovery_path);
            }
        }
    }
    if let Some(pidfile) = pidfile_path {
        let _ = std::fs::remove_file(pidfile);
    }
}
