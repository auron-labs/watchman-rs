/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use crate::sync;
use std::fs::OpenOptions;
use std::io;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, RwLock};

const MAX_LOG_SIZE: usize = 10 * 1024 * 1024;
const MAX_LOG_SIZE_BYTES: u64 = MAX_LOG_SIZE as u64;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LogLevel {
    Off,
    #[default]
    Err,
    Debug,
}

impl LogLevel {
    pub fn parse(label: &str) -> Option<Self> {
        match label {
            "off" => Some(Self::Off),
            "error" => Some(Self::Err),
            "debug" => Some(Self::Debug),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Err => "error",
            Self::Debug => "debug",
        }
    }

    pub fn from_startup_value(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Off),
            1 => Some(Self::Err),
            2 => Some(Self::Debug),
            _ => None,
        }
    }

    pub fn startup_value(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::Err => 1,
            Self::Debug => 2,
        }
    }

    pub fn allows(self, level: Self) -> bool {
        match self {
            Self::Off => false,
            Self::Err => matches!(level, Self::Err),
            Self::Debug => true,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct LoggingState {
    log_path: Option<PathBuf>,
    level: LogLevel,
    verbose: bool,
    stderr_errors: bool,
}

static FILE_LOCK: Mutex<()> = Mutex::new(());

static STATE: RwLock<LoggingState> = RwLock::new(LoggingState {
    log_path: None,
    level: LogLevel::Err,
    verbose: false,
    stderr_errors: false,
});

pub fn initialize(
    log_path: Option<&Path>,
    level: LogLevel,
    verbose: bool,
    stderr_errors: bool,
) -> io::Result<()> {
    let _file_guard = sync::lock(&FILE_LOCK);
    if let Some(path) = log_path {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        rotate_if_needed(path, 0)?;
        OpenOptions::new().create(true).append(true).open(path)?;
    }
    let mut state = sync::write(&STATE);
    state.log_path = log_path.map(Path::to_path_buf);
    state.level = if verbose && log_path.is_none() {
        LogLevel::Debug
    } else {
        level
    };
    state.verbose = verbose;
    state.stderr_errors = stderr_errors;
    Ok(())
}

pub fn log_path() -> Option<PathBuf> {
    sync::read(&STATE).log_path.clone()
}

#[cfg(test)]
pub(crate) fn log_level() -> LogLevel {
    sync::read(&STATE).level
}

pub fn set_log_level(level: LogLevel) {
    let mut state = sync::write(&STATE);
    state.level = level;
}

#[cfg(test)]
pub(crate) fn is_verbose() -> bool {
    sync::read(&STATE).verbose
}

/// Logs `text`, reporting a failure to write it on stderr: a daemon that cannot
/// log must not fail the work it was logging about.
pub fn write_log(level: LogLevel, text: &str) {
    if let Err(err) = try_write_log(level, text) {
        let _ = writeln!(io::stderr(), "failed to write log: {err}");
    }
}

/// Logs `text`, returning the write failure for the caller that must report it.
pub fn try_write_log(level: LogLevel, text: &str) -> io::Result<()> {
    let (path, verbose, stderr_errors, current_level) = {
        let state = sync::read(&STATE);
        (
            state.log_path.clone(),
            state.verbose,
            state.stderr_errors,
            state.level,
        )
    };
    if !current_level.allows(level) {
        return Ok(());
    }
    let mut line = format!("[{}] {text}", level.as_str());
    if line.len() >= MAX_LOG_SIZE {
        line.truncate(line.floor_char_boundary(MAX_LOG_SIZE - 1));
    }
    line.push('\n');
    if let Some(path) = path {
        let _file_guard = sync::lock(&FILE_LOCK);
        rotate_if_needed(&path, line.len() as u64)?;
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        file.write_all(line.as_bytes())?;
    }
    if verbose || (stderr_errors && level == LogLevel::Err) {
        io::stderr().write_all(line.as_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn reset_for_test() {
    let mut state = sync::write(&STATE);
    state.log_path = None;
    state.level = LogLevel::Err;
    state.verbose = false;
    state.stderr_errors = false;
}

fn rotate_if_needed(path: &Path, incoming_bytes: u64) -> io::Result<()> {
    let current_bytes = match std::fs::metadata(path) {
        Ok(metadata) => metadata.len(),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    if current_bytes.saturating_add(incoming_bytes) <= MAX_LOG_SIZE_BYTES {
        return Ok(());
    }

    let rotated_path = rotated_path(path);
    match std::fs::remove_file(&rotated_path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }

    if current_bytes > MAX_LOG_SIZE_BYTES {
        let mut source = std::fs::File::open(path)?;
        source.seek(SeekFrom::End(-MAX_LOG_SIZE_BYTES.cast_signed()))?;
        let mut rotated = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&rotated_path)?;
        io::copy(&mut source.take(MAX_LOG_SIZE_BYTES), &mut rotated)?;
        std::fs::remove_file(path)?;
    } else {
        match std::fs::rename(path, &rotated_path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

pub(crate) fn rotated_path(path: &Path) -> PathBuf {
    path.with_added_extension("1")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_file_rotation_keeps_active_and_previous_files_bounded() {
        let _guard = test_support::env_lock();
        reset_for_test();

        let dir = test_support::tempdir();
        let path = dir.path().join("watchman.log");
        initialize(Some(&path), LogLevel::Debug, false, false).unwrap();

        try_write_log(LogLevel::Debug, &"x".repeat(MAX_LOG_SIZE + 1)).unwrap();
        try_write_log(LogLevel::Debug, "after rotation").unwrap();
        reset_for_test();

        assert!(
            std::fs::metadata(&path).unwrap().len() <= MAX_LOG_SIZE_BYTES,
            "active log exceeded the size limit"
        );
        assert!(
            std::fs::metadata(rotated_path(&path)).unwrap().len() <= MAX_LOG_SIZE_BYTES,
            "rotated log exceeded the size limit"
        );
        let active = std::fs::read_to_string(&path).unwrap();
        assert!(active.contains("after rotation"), "{active}");
        assert!(
            !active.contains("xxxx"),
            "the oversized line was not rotated out"
        );
    }

    #[test]
    fn verbose_flag_implies_debug_level_when_no_logfile_is_set() {
        let _lock = test_support::env_lock();
        reset_for_test();
        initialize(None, LogLevel::Err, true, false).unwrap();

        assert!(is_verbose());
        assert_eq!(log_level(), LogLevel::Debug);

        reset_for_test();
    }

    #[test]
    fn verbose_flag_keeps_explicit_log_level_when_logfile_is_set() {
        let _lock = test_support::env_lock();
        reset_for_test();
        let (_dir, log_dir) = test_support::temp_root();
        let log_path = log_dir.join("watchman.log");
        initialize(Some(&log_path), LogLevel::Err, true, false).unwrap();

        try_write_log(LogLevel::Debug, "debug-below-explicit-level").unwrap();
        try_write_log(LogLevel::Err, "verbose-with-logfile").unwrap();

        let contents = std::fs::read_to_string(&log_path).unwrap();
        assert!(contents.contains("verbose-with-logfile"));
        assert!(
            !contents.contains("debug-below-explicit-level"),
            "{contents}"
        );

        reset_for_test();
    }
}
