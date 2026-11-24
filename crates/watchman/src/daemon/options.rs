/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! What a daemon process is started with, and the command line that
//! re-executes it in the foreground.

use std::ffi::OsString;
use std::path::PathBuf;

use crate::logging::LogLevel;

const FOREGROUND: &str = "--foreground";
const NO_SITE_SPAWNER: &str = "--no-site-spawner";
#[cfg(not(windows))]
const UNIX_LISTENER_PATH: &str = "--unix-listener-path";
#[cfg(windows)]
const NAMED_PIPE_PATH: &str = "--named-pipe-path";
const LOGFILE: &str = "--logfile";
const STARTUP_LOG_LEVEL: &str = "--log-level";
const VERBOSE: &str = "--verbose";
const STATEFILE: &str = "--statefile";
const PIDFILE: &str = "--pidfile";
const NO_SAVE_STATE: &str = "--no-save-state";

#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is an independent command-line switch"
)]
#[derive(Clone, Debug, Default)]
pub struct DaemonOptions {
    pub foreground: bool,
    pub inetd: bool,
    pub no_site_spawner: bool,
    /// The socket the daemon listens on, or the named pipe on Windows.
    pub listener: PathBuf,
    pub logfile: Option<PathBuf>,
    pub log_level: Option<LogLevel>,
    pub verbose: bool,
    pub statefile: Option<PathBuf>,
    pub no_save_state: bool,
    pub pidfile: Option<PathBuf>,
}

impl DaemonOptions {
    /// The options of a daemon started with no flags but its listener.
    #[cfg(unix)]
    pub(crate) fn listening_on(listener: PathBuf) -> Self {
        Self {
            listener,
            ..Self::default()
        }
    }

    /// The command line that makes a re-exec'd daemon parse back into these
    /// arguments in `--foreground` mode. Only the listener flag differs by
    /// platform.
    pub(crate) fn foreground_argv(&self) -> Vec<OsString> {
        let mut argv = vec![OsString::from(FOREGROUND)];
        let mut push = |flag: &str, value: OsString| {
            argv.push(flag.into());
            argv.push(value);
        };
        #[cfg(windows)]
        push(NAMED_PIPE_PATH, self.listener.clone().into());
        #[cfg(not(windows))]
        push(UNIX_LISTENER_PATH, self.listener.clone().into());
        if let Some(logfile) = &self.logfile {
            push(LOGFILE, logfile.clone().into());
        }
        if let Some(log_level) = self.log_level {
            push(
                STARTUP_LOG_LEVEL,
                log_level.startup_value().to_string().into(),
            );
        }
        if let Some(statefile) = &self.statefile {
            push(STATEFILE, statefile.clone().into());
        }
        if let Some(pidfile) = &self.pidfile {
            push(PIDFILE, pidfile.clone().into());
        }
        for (enabled, flag) in [
            (self.no_save_state, NO_SAVE_STATE),
            (self.verbose, VERBOSE),
            (self.no_site_spawner, NO_SITE_SPAWNER),
        ] {
            if enabled {
                argv.push(flag.into());
            }
        }
        argv
    }
}
