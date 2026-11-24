/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The daemon process: how it starts, where it listens, and how it serves
//! client connections.

mod connection;
mod launch;
#[cfg(unix)]
mod listener;
#[cfg(windows)]
mod named_pipe;
mod options;
mod paths;

use std::io;
use std::time::Duration;

use anyhow::Context;

use crate::config::{Configuration, initialize_global_config_for_daemon};
use crate::logging::{self, LogLevel};
use crate::protocol::ProtocolState;
use crate::signals;

use connection::{SharedState, handle_client};

pub use launch::{ProcessLock, run_foreground, spawn_background};
#[cfg(unix)]
pub use listener::ensure_runtime_directory;
pub use options::DaemonOptions;
#[cfg(windows)]
pub use paths::default_named_pipe_path;
#[cfg(unix)]
pub(crate) use paths::default_state_and_log_files;
#[cfg(unix)]
pub use paths::{default_socket_path, discovery_file_path, read_discovery_socket_path};

#[cfg(unix)]
use listener::Endpoint;
#[cfg(windows)]
use named_pipe::Endpoint;

/// How often the accept loop wakes with no client to give watchers and
/// triggers a turn.
const ACCEPT_POLL: Duration = Duration::from_millis(25);

/// A source of client connections that waits at most [`ACCEPT_POLL`].
trait Acceptor {
    type Stream: connection::ClientStream + Send + 'static;

    /// The next connected client, or `None` when none arrived in time.
    fn accept(&mut self) -> io::Result<Option<Self::Stream>>;
}

/// Runs the daemon until it is asked to stop. `ready` runs once the endpoint
/// is bound and published, before the first client is accepted.
fn serve(args: &DaemonOptions, ready: impl FnOnce() -> anyhow::Result<()>) -> anyhow::Result<()> {
    signals::install_signal_handlers().context("installing signal handlers")?;
    let config_warning =
        initialize_global_config_for_daemon().context("loading global watchman config")?;
    let config = Configuration::global().context("loading global watchman config")?;
    let endpoint = Endpoint::prepare(args, &config)?;
    // After the endpoint: the default log lives in the runtime directory that
    // `prepare` creates with owner-only access.
    logging::initialize(
        args.logfile.as_deref(),
        args.log_level.unwrap_or(LogLevel::Err),
        args.verbose,
        args.foreground,
    )?;
    if let Some(err) = config_warning {
        logging::write_log(
            LogLevel::Err,
            &format!("failed to load global watchman config: {err}"),
        );
    }
    let mut acceptor = endpoint.bind()?;
    let (initial_state, warnings) =
        ProtocolState::restore_from_statefile(paths::select_statefile(args), &endpoint.sockname())?;
    for warning in warnings {
        logging::write_log(LogLevel::Err, &warning);
    }
    let shared = SharedState::new(initial_state);

    endpoint.publish()?;
    ready()?;

    while !signals::should_stop() {
        match acceptor.accept()? {
            Some(stream) => {
                let shared = shared.clone();
                std::thread::spawn(move || {
                    if let Err(err) = handle_client(stream, &shared) {
                        logging::write_log(LogLevel::Err, &format!("client disconnected: {err:#}"));
                    }
                });
            }
            None => {
                if let Some(mut state) = shared.try_lock() {
                    state.run_runtime_activity();
                }
            }
        }
    }

    shared.lock().persist_state()?;
    drop(acceptor);
    endpoint.cleanup();
    if let Some(pidfile) = &args.pidfile {
        let _ = std::fs::remove_file(pidfile);
    }
    Ok(())
}
