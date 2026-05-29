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

impl LogLevel {
    pub fn parse(label: &str) -> Option<Self> {
        match label {
            "off" => Some(Self::Off),
            "error" => Some(Self::Err),
            "debug" => Some(Self::Debug),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Err => "error",
            Self::Debug => "debug",
        }
    }
}

#[derive(Clone, Debug, Default)]
struct LoggingState {
    log_path: Option<PathBuf>,
}

pub fn initialize(log_path: Option<&Path>) -> io::Result<()> {
    if let Some(path) = log_path {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        OpenOptions::new().create(true).append(true).open(path)?;
    }
    let mut state = state().write().expect("logging state lock poisoned");
    state.log_path = log_path.map(Path::to_path_buf);
    Ok(())
}

pub fn log_path() -> Option<PathBuf> {
    state()
        .read()
        .expect("logging state lock poisoned")
        .log_path
        .clone()
}

pub fn write_log(level: LogLevel, text: &str) -> io::Result<()> {
    let Some(path) = log_path() else {
        return Ok(());
    };
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(file, "[{}] {text}", level.as_str())
}

pub fn reset_for_test() {
    let mut state = state().write().expect("logging state lock poisoned");
    state.log_path = None;
}

fn state() -> &'static RwLock<LoggingState> {
    static STATE: OnceLock<RwLock<LoggingState>> = OnceLock::new();
    STATE.get_or_init(|| RwLock::new(LoggingState::default()))
}
