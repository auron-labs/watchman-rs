/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::path::PathBuf;

use structopt::StructOpt;

use crate::audit::AuditCmd;
use crate::rage::RageCmd;

pub const FOREGROUND: &str = "--foreground";
pub const NO_SPAWN: &str = "--no-spawn";
pub const UNIX_LISTENER_PATH: &str = "--unix-listener-path";
pub const NAMED_PIPE_PATH: &str = "--named-pipe-path";
pub const LOGFILE: &str = "--logfile";
pub const STATEFILE: &str = "--statefile";
pub const PIDFILE: &str = "--pidfile";

#[derive(Debug)]
pub enum Command {
    Audit(AuditCmd),
    Rage(RageCmd),
}

#[derive(Debug)]
pub enum Invocation {
    Daemon(Args),
    Command(Command),
}

#[derive(StructOpt, Debug)]
#[structopt(about = "Watchman daemon and diagnostic commands")]
pub struct Cli {
    #[structopt(subcommand)]
    command: Option<CliCommand>,

    #[structopt(flatten)]
    daemon: DaemonArgs,
}

#[derive(StructOpt, Debug)]
enum CliCommand {
    #[structopt(name = "audit")]
    Audit(AuditCmd),
    #[structopt(name = "rage")]
    Rage(RageCmd),
}

#[derive(Clone, Debug, Default, StructOpt)]
struct DaemonArgs {
    #[structopt(long = "foreground")]
    foreground: bool,

    #[structopt(long = "no-spawn", hidden = true)]
    no_spawn: bool,

    #[structopt(long = "unix-listener-path", parse(from_os_str))]
    unix_listener_path: Option<PathBuf>,

    #[structopt(long = "named-pipe-path", parse(from_os_str))]
    named_pipe_path: Option<PathBuf>,

    #[structopt(long = "logfile", parse(from_os_str))]
    logfile: Option<PathBuf>,

    #[structopt(long = "statefile", parse(from_os_str))]
    statefile: Option<PathBuf>,

    #[structopt(long = "pidfile", parse(from_os_str))]
    pidfile: Option<PathBuf>,
}

impl Cli {
    pub fn from_iter_safe<I, T>(iter: I) -> Result<Self, structopt::clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        <Self as StructOpt>::from_iter_safe(iter)
    }

    pub fn into_invocation(self) -> anyhow::Result<Invocation> {
        match self.command {
            Some(command) => {
                if self.daemon.has_any() {
                    anyhow::bail!("daemon flags cannot be combined with subcommands");
                }

                Ok(Invocation::Command(match command {
                    CliCommand::Audit(cmd) => Command::Audit(cmd),
                    CliCommand::Rage(cmd) => Command::Rage(cmd),
                }))
            }
            None => Ok(Invocation::Daemon(self.daemon.try_into()?)),
        }
    }
}

impl DaemonArgs {
    fn has_any(&self) -> bool {
        self.foreground
            || self.no_spawn
            || self.unix_listener_path.is_some()
            || self.named_pipe_path.is_some()
            || self.logfile.is_some()
            || self.statefile.is_some()
            || self.pidfile.is_some()
    }
}

impl TryFrom<DaemonArgs> for Args {
    type Error = anyhow::Error;

    fn try_from(args: DaemonArgs) -> Result<Self, Self::Error> {
        validate_named_pipe_path(args.named_pipe_path.as_ref())?;
        let unix_listener_path = args
            .unix_listener_path
            .ok_or_else(|| anyhow::anyhow!("missing --unix-listener-path"))?;

        Ok(Self {
            foreground: args.foreground,
            unix_listener_path,
            named_pipe_path: args.named_pipe_path,
            logfile: args.logfile,
            statefile: args.statefile,
            pidfile: args.pidfile,
        })
    }
}

#[derive(Clone, Debug)]
pub struct Args {
    pub foreground: bool,
    pub unix_listener_path: PathBuf,
    pub named_pipe_path: Option<PathBuf>,
    pub logfile: Option<PathBuf>,
    pub statefile: Option<PathBuf>,
    pub pidfile: Option<PathBuf>,
}

impl Args {
    pub fn parse<I>(mut argv: I) -> anyhow::Result<Self>
    where
        I: Iterator<Item = String>,
    {
        let _bin = argv.next();
        let mut foreground = false;
        let mut no_spawn = false;
        let mut unix_listener_path = None;
        let mut named_pipe_path = None;
        let mut logfile = None;
        let mut statefile = None;
        let mut pidfile = None;

        for arg in argv {
            if arg == FOREGROUND {
                foreground = true;
                continue;
            }
            if arg == NO_SPAWN {
                no_spawn = true;
                continue;
            }
            if let Some(v) = arg.strip_prefix("--unix-listener-path=") {
                unix_listener_path = Some(PathBuf::from(v));
            } else if let Some(v) = arg.strip_prefix("--named-pipe-path=") {
                named_pipe_path = Some(PathBuf::from(v));
            } else if let Some(v) = arg.strip_prefix("--logfile=") {
                logfile = Some(PathBuf::from(v));
            } else if let Some(v) = arg.strip_prefix("--statefile=") {
                statefile = Some(PathBuf::from(v));
            } else if let Some(v) = arg.strip_prefix("--pidfile=") {
                pidfile = Some(PathBuf::from(v));
            } else {
                anyhow::bail!("unrecognized argument: {arg}");
            }
        }

        validate_named_pipe_path(named_pipe_path.as_ref())?;
        let unix_listener_path =
            unix_listener_path.ok_or_else(|| anyhow::anyhow!("missing --unix-listener-path"))?;
        let _ = no_spawn;
        Ok(Self {
            foreground,
            unix_listener_path,
            named_pipe_path,
            logfile,
            statefile,
            pidfile,
        })
    }
}

fn validate_named_pipe_path(named_pipe_path: Option<&PathBuf>) -> anyhow::Result<()> {
    if named_pipe_path.is_some() {
        anyhow::bail!(
            "--named-pipe-path is not supported in this build; use --unix-listener-path instead"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::Args;
    use super::Cli;
    use super::Command;
    use super::Invocation;

    #[test]
    fn parse_rejects_unknown_arguments() {
        let err = Args::parse(
            [
                "watchman",
                "--unix-listener-path=/tmp/watchman.sock",
                "--bogus",
            ]
            .into_iter()
            .map(str::to_string),
        )
        .expect_err("unknown args should fail fast");

        assert!(err.to_string().contains("unrecognized argument: --bogus"));
    }

    #[test]
    fn parse_accepts_known_daemon_arguments() {
        let args = Args::parse(
            [
                "watchman",
                "--foreground",
                "--no-spawn",
                "--unix-listener-path=/tmp/watchman.sock",
                "--logfile=/tmp/watchman.log",
            ]
            .into_iter()
            .map(str::to_string),
        )
        .expect("known daemon args should parse");

        assert!(args.foreground);
        assert_eq!(args.unix_listener_path, PathBuf::from("/tmp/watchman.sock"));
        assert_eq!(args.logfile, Some(PathBuf::from("/tmp/watchman.log")));
    }

    #[test]
    fn cli_parses_daemon_flags_without_subcommand() {
        let cli = Cli::from_iter_safe([
            "watchman",
            "--foreground",
            "--no-spawn",
            "--unix-listener-path",
            "/tmp/watchman.sock",
        ])
        .expect("daemon flags should parse");

        let Invocation::Daemon(args) = cli
            .into_invocation()
            .expect("daemon invocation should work")
        else {
            panic!("expected daemon invocation");
        };

        assert!(args.foreground);
        assert_eq!(args.unix_listener_path, PathBuf::from("/tmp/watchman.sock"));
    }

    #[test]
    fn cli_parses_audit_subcommand() {
        let cli = Cli::from_iter_safe(["watchman", "audit", "/tmp/repo"])
            .expect("audit subcommand should parse");

        let Invocation::Command(Command::Audit(_)) =
            cli.into_invocation().expect("audit invocation should work")
        else {
            panic!("expected audit command invocation");
        };
    }

    #[test]
    fn cli_rejects_mixing_subcommands_and_daemon_flags() {
        let err = Cli::from_iter_safe(["watchman", "audit", "/tmp/repo", "--foreground"])
            .expect_err("subcommands should not accept daemon flags");

        assert!(
            err.to_string().contains("--foreground")
                || err
                    .to_string()
                    .contains("daemon flags cannot be combined with subcommands")
        );
    }

    #[test]
    fn parse_rejects_named_pipe_path() {
        let err = Args::parse(
            [
                "watchman",
                "--unix-listener-path=/tmp/watchman.sock",
                "--named-pipe-path=\\\\.\\pipe\\watchman",
            ]
            .into_iter()
            .map(str::to_string),
        )
        .expect_err("named pipe path should be rejected explicitly");

        assert!(
            err.to_string()
                .contains("--named-pipe-path is not supported")
        );
    }
}
