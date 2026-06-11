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
use std::sync::{OnceLock, RwLock};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LogLevel {
    Off,
    Err,
    Debug,
}

impl Default for LogLevel {
    fn default() -> Self {
        Self::Err
    }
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
}

pub fn initialize(log_path: Option<&Path>, level: LogLevel) -> io::Result<()> {
    if let Some(path) = log_path {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        OpenOptions::new().create(true).append(true).open(path)?;
    }
    let mut state = state().write().expect("logging state lock poisoned");
    state.log_path = log_path.map(Path::to_path_buf);
    state.level = level;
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

pub fn write_log(level: LogLevel, text: &str) -> io::Result<()> {
    let state = state().read().expect("logging state lock poisoned");
    if !state.level.allows(level) {
        return Ok(());
    }
    let Some(path) = state.log_path.clone() else {
        return Ok(());
    };
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(file, "[{}] {text}", level.as_str())
}

pub fn reset_for_test() {
    let mut state = state().write().expect("logging state lock poisoned");
    state.log_path = None;
    state.level = LogLevel::Err;
}

fn state() -> &'static RwLock<LoggingState> {
    static STATE: OnceLock<RwLock<LoggingState>> = OnceLock::new();
    STATE.get_or_init(|| RwLock::new(LoggingState::default()))
}
