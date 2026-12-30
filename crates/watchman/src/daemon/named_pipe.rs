//! The Windows named-pipe endpoint.
//!
//! Tokio drives the pipe, so the daemon's blocking connection threads reach it
//! through a runtime handle. Accepting happens on the runtime and hands each
//! connected pipe to the accept loop over a channel.

use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use anyhow::Context;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tokio::runtime::{Builder, Handle, Runtime};

use super::DaemonOptions;
use crate::config::Configuration;

use super::connection::{ClientStream, IDLE_POLL};
use super::{ACCEPT_POLL, Acceptor};

/// A share of the pipe runtime. The runtime is shut down when the last share
/// drops, so connection threads never poll a runtime that has already gone,
/// and it is never dropped blockingly from inside an async context (the
/// daemon may be started from one).
struct SharedRuntime {
    handle: Handle,
    owner: Option<Arc<Runtime>>,
}

impl SharedRuntime {
    fn new(runtime: Runtime) -> Self {
        Self {
            handle: runtime.handle().clone(),
            owner: Some(Arc::new(runtime)),
        }
    }

    fn share(&self) -> Self {
        Self {
            handle: self.handle.clone(),
            owner: self.owner.clone(),
        }
    }
}

impl Drop for SharedRuntime {
    fn drop(&mut self) {
        if let Some(runtime) = self.owner.take().and_then(Arc::into_inner) {
            runtime.shutdown_background();
        }
    }
}

/// A connected pipe used from a blocking connection thread.
pub(super) struct PipeStream {
    pipe: NamedPipeServer,
    runtime: SharedRuntime,
    idle_timeout: Duration,
}

impl Read for PipeStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let idle_timeout = self.idle_timeout;
        // `timeout` registers its timer when called, so it must be called
        // inside the runtime rather than passed to `block_on` ready-made.
        let read = async { tokio::time::timeout(idle_timeout, self.pipe.read(buf)).await };
        match self.runtime.handle.block_on(read) {
            Ok(result) => result,
            Err(_elapsed) => Err(io::ErrorKind::TimedOut.into()),
        }
    }
}

impl Write for PipeStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.runtime.handle.block_on(self.pipe.write(buf))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.runtime.handle.block_on(self.pipe.flush())
    }
}

impl ClientStream for PipeStream {
    fn set_idle_timeout(&mut self, timeout: Duration) -> io::Result<()> {
        self.idle_timeout = timeout;
        Ok(())
    }
}

pub(super) struct PipeAcceptor {
    runtime: SharedRuntime,
    connected: mpsc::Receiver<io::Result<NamedPipeServer>>,
}

impl Acceptor for PipeAcceptor {
    type Stream = PipeStream;

    fn accept(&mut self) -> io::Result<Option<PipeStream>> {
        match self.connected.recv_timeout(ACCEPT_POLL) {
            Ok(pipe) => Ok(Some(PipeStream {
                pipe: pipe?,
                runtime: self.runtime.share(),
                idle_timeout: IDLE_POLL,
            })),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "named-pipe accept task ended",
            )),
        }
    }
}

pub(super) struct Endpoint {
    pipe_path: PathBuf,
}

impl Endpoint {
    #[expect(
        clippy::unnecessary_wraps,
        reason = "shares its signature with the Unix endpoint, whose preparation can fail"
    )]
    pub(super) fn prepare(args: &DaemonOptions, _config: &Configuration) -> anyhow::Result<Self> {
        Ok(Self {
            pipe_path: args.listener.clone(),
        })
    }

    pub(super) fn sockname(&self) -> String {
        self.pipe_path.display().to_string()
    }

    pub(super) fn bind(&self) -> anyhow::Result<PipeAcceptor> {
        let runtime = SharedRuntime::new(
            Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .context("starting the named-pipe runtime")?,
        );
        let (sender, connected) = mpsc::channel();
        let pipe_path = self.pipe_path.clone();
        let mut server = {
            let _guard = runtime.handle.enter();
            ServerOptions::new()
                .create(&pipe_path)
                .with_context(|| format!("creating named pipe {}", pipe_path.display()))?
        };
        // A pipe instance serves one client, so the next instance is created
        // before the connected one is handed off.
        runtime.handle.spawn(async move {
            loop {
                if let Err(err) = server.connect().await {
                    let _ = sender.send(Err(err));
                    return;
                }
                let next = match ServerOptions::new().create(&pipe_path) {
                    Ok(next) => next,
                    Err(err) => {
                        let _ = sender.send(Err(err));
                        return;
                    }
                };
                if sender
                    .send(Ok(std::mem::replace(&mut server, next)))
                    .is_err()
                {
                    return;
                }
            }
        });
        Ok(PipeAcceptor { runtime, connected })
    }

    #[expect(
        clippy::unused_self,
        clippy::unnecessary_wraps,
        reason = "shares its signature with the unix endpoint, which publishes a discovery file"
    )]
    pub(super) fn publish(&self) -> anyhow::Result<()> {
        Ok(())
    }

    #[expect(
        clippy::unused_self,
        reason = "shares its signature with the unix endpoint, which removes its socket"
    )]
    pub(super) fn cleanup(&self) {}
}
