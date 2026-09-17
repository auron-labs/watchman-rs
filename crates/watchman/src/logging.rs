/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::fs::OpenOptions;
use std::io;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, RwLock};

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

    /// The `--log-level` startup spelling accepted by [`Self::from_startup_value`].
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
}

pub fn initialize(log_path: Option<&Path>, level: LogLevel, verbose: bool) -> io::Result<()> {
    if let Some(path) = log_path {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        OpenOptions::new().create(true).append(true).open(path)?;
    }
    let mut state = state().write().expect("logging state lock poisoned");
    state.log_path = log_path.map(Path::to_path_buf);
    state.level = if verbose && log_path.is_none() {
        LogLevel::Debug
    } else {
        level
    };
    state.verbose = verbose;
    Ok(())
}

pub fn log_path() -> Option<PathBuf> {
    state()
        .read()
        .expect("logging state lock poisoned")
        .log_path
        .clone()
}

pub fn log_level() -> LogLevel {
    state().read().expect("logging state lock poisoned").level
}

pub fn set_log_level(level: LogLevel) {
    let mut state = state().write().expect("logging state lock poisoned");
    state.level = level;
}

pub fn is_verbose() -> bool {
    state().read().expect("logging state lock poisoned").verbose
}

pub fn write_log(level: LogLevel, text: &str) -> io::Result<()> {
    let (path, verbose, current_level) = {
        let state = state().read().expect("logging state lock poisoned");
        (state.log_path.clone(), state.verbose, state.level)
    };
    if !current_level.allows(level) {
        return Ok(());
    }
    let line = format!("[{}] {text}", level.as_str());
    if let Some(path) = path {
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        writeln!(file, "{line}")?;
    }
    if verbose {
        let mut stderr = stderr_lock().lock().expect("stderr lock poisoned");
        writeln!(stderr, "{line}")?;
    }
    Ok(())
}

pub fn reset_for_test() {
    let mut state = state().write().expect("logging state lock poisoned");
    state.log_path = None;
    state.level = LogLevel::Err;
    state.verbose = false;
}

fn state() -> &'static RwLock<LoggingState> {
    static STATE: OnceLock<RwLock<LoggingState>> = OnceLock::new();
    STATE.get_or_init(|| RwLock::new(LoggingState::default()))
}

fn stderr_lock() -> &'static Mutex<std::io::Stderr> {
    static STDERR_LOCK: OnceLock<Mutex<std::io::Stderr>> = OnceLock::new();
    STDERR_LOCK.get_or_init(|| Mutex::new(std::io::stderr()))
}
