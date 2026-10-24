/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::ffi::OsString;
use std::path::PathBuf;

#[cfg(windows)]
use anyhow::Context;
use clap::{Args as ClapArgs, Parser, Subcommand};

use crate::audit::AuditCmd;
use crate::diag::DiagCmd;
use crate::rage::RageCmd;

pub const FOREGROUND: &str = "--foreground";
pub const FOREGROUND_SHORT: &str = "-f";
pub const INETD: &str = "--inetd";
pub const NO_SPAWN: &str = "--no-spawn";
pub const NO_LOCAL: &str = "--no-local";
pub const NO_SITE_SPAWNER: &str = "--no-site-spawner";
pub const NO_SITE_SPAWNER_SHORT: &str = "-S";
pub const SOCKNAME: &str = "--sockname";
pub const SOCKNAME_SHORT: &str = "-U";
pub const UNIX_LISTENER_PATH: &str = "--unix-listener-path";
pub const UNIX_LISTENER_PATH_SHORT: &str = "-u";
pub const NAMED_PIPE_PATH: &str = "--named-pipe-path";
pub const LOGFILE: &str = "--logfile";
pub const LOGFILE_SHORT: &str = "-o";
pub const STARTUP_LOG_LEVEL: &str = "--log-level";
pub const VERBOSE: &str = "--verbose";
pub const STATEFILE: &str = "--statefile";
pub const PIDFILE: &str = "--pidfile";
pub const NO_SAVE_STATE: &str = "--no-save-state";
pub const NO_SAVE_STATE_SHORT: &str = "-n";

const OUTPUT_ENCODING: &str = "--output-encoding";
const SERVER_ENCODING: &str = "--server-encoding";
const PRETTY: &str = "--pretty";
const NO_PRETTY: &str = "--no-pretty";
const PERSISTENT: &str = "--persistent";
const PERSISTENT_SHORT: &str = "-p";
const JSON_COMMAND: &str = "--json-command";
const JSON_COMMAND_SHORT: &str = "-j";

#[derive(Debug)]
pub enum Command {
    Audit(AuditCmd),
    Diag(DiagCmd),
    Rage(RageCmd),
}

#[derive(Debug)]
pub enum Invocation {
    Daemon(Args),
    Command(Command),
    Request(RequestCommand),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestOutputEncoding {
    Json,
    Bser,
    BserV2,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestServerEncoding {
    Json,
    Bser,
    BserV2,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RequestCommand {
    pub command: String,
    pub args: Vec<String>,
    pub json_stdin: bool,
    pub sockname: Option<PathBuf>,
    pub named_pipe_path: Option<PathBuf>,
    pub logfile: Option<PathBuf>,
    pub log_level: Option<crate::logging::LogLevel>,
    pub verbose: bool,
    pub statefile: Option<PathBuf>,
    pub no_save_state: bool,
    pub pidfile: Option<PathBuf>,
    pub no_site_spawner: bool,
    pub server_encoding: RequestServerEncoding,
    pub server_encoding_explicit: bool,
    pub output_encoding: RequestOutputEncoding,
    pub output_encoding_explicit: bool,
    pub pretty: bool,
    pub persistent: bool,
    pub no_spawn: bool,
    pub no_local: bool,
}

#[derive(Parser, Debug)]
#[command(
    about = "Watchman client, daemon, and diagnostic commands",
    after_help = "Client requests:
    watchman [OPTIONS] COMMAND [ARGS...]
    watchman [OPTIONS] -j < request.json

Client options:
    -j, --json-command             Read one JSON array or BSER request from stdin
    -p, --persistent               Wait for further responses
        --server-encoding <FORMAT> Server encoding: json, bser (default), bser-v2
        --output-encoding <FORMAT> Output encoding: json (default), bser, bser-v2
        --pretty                  Pretty print JSON output
        --no-pretty               Use compact JSON output; overrides --pretty
        --no-local                Disable local fallback when --no-spawn is set"
)]
pub struct Cli {
    #[command(subcommand)]
    command: Option<CliCommand>,

    #[command(flatten)]
    daemon: DaemonArgs,
}

#[derive(Subcommand, Debug)]
enum CliCommand {
    #[command(
        name = "audit",
        about = "Audit Watchman's in-memory database with the filesystem"
    )]
    Audit(AuditCmd),
    #[command(
        name = "diag",
        about = "Collect a diagnostic report from the running Watchman service"
    )]
    Diag(DiagCmd),
    #[command(
        name = "rage",
        about = "Legacy diagnostic command; use `watchman diag` for shareable diagnostics"
    )]
    Rage(RageCmd),
}

#[derive(Clone, Debug, Default, ClapArgs)]
struct DaemonArgs {
    #[arg(short = 'f', long = "foreground")]
    foreground: bool,

    #[arg(long = "inetd")]
    inetd: bool,

    #[arg(short = 'S', long = "no-site-spawner")]
    no_site_spawner: bool,

    #[arg(long = "no-spawn", help = "Do not start a daemon if none is reachable")]
    no_spawn: bool,

    #[arg(short = 'U', long = "sockname")]
    sockname: Option<PathBuf>,

    #[arg(short = 'u', long = "unix-listener-path")]
    unix_listener_path: Option<PathBuf>,

    #[arg(long = "named-pipe-path")]
    named_pipe_path: Option<PathBuf>,

    #[arg(short = 'o', long = "logfile")]
    logfile: Option<PathBuf>,

    #[arg(long = "log-level")]
    log_level: Option<u8>,

    #[arg(long = "verbose")]
    verbose: bool,

    #[arg(long = "statefile")]
    statefile: Option<PathBuf>,

    #[arg(short = 'n', long = "no-save-state")]
    no_save_state: bool,

    #[arg(long = "pidfile")]
    pidfile: Option<PathBuf>,
}

impl Cli {
    pub fn from_iter_safe<I, T>(iter: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        Self::try_parse_from(iter)
    }

    pub fn into_invocation(self) -> anyhow::Result<Invocation> {
        match self.command {
            Some(command) => {
                if self.daemon.has_any() {
                    anyhow::bail!("daemon flags cannot be combined with subcommands");
                }

                Ok(Invocation::Command(match command {
                    CliCommand::Audit(cmd) => Command::Audit(cmd),
                    CliCommand::Diag(cmd) => Command::Diag(cmd),
                    CliCommand::Rage(cmd) => Command::Rage(cmd),
                }))
            }
            None => {
                if self.daemon.foreground || self.daemon.inetd {
                    Ok(Invocation::Daemon(self.daemon.try_into()?))
                } else {
                    Ok(Invocation::Request(self.daemon.into_null_request()?))
                }
            }
        }
    }
}

impl DaemonArgs {
    fn has_any(&self) -> bool {
        self.foreground
            || self.inetd
            || self.no_site_spawner
            || self.no_spawn
            || self.sockname.is_some()
            || self.unix_listener_path.is_some()
            || self.named_pipe_path.is_some()
            || self.logfile.is_some()
            || self.log_level.is_some()
            || self.verbose
            || self.statefile.is_some()
            || self.no_save_state
            || self.pidfile.is_some()
    }

    fn into_null_request(self) -> anyhow::Result<RequestCommand> {
        let sockname = match (self.sockname, self.unix_listener_path) {
            (Some(sockname), Some(unix_listener_path)) if sockname != unix_listener_path => {
                anyhow::bail!(
                    "--sockname and --unix-listener-path must point to the same path when both are provided"
                )
            }
            (Some(sockname), _) => Some(sockname),
            (None, unix_listener_path) => unix_listener_path,
        };

        Ok(RequestCommand {
            command: String::new(),
            args: Vec::new(),
            json_stdin: false,
            sockname,
            named_pipe_path: select_named_pipe_path(self.named_pipe_path)?,
            logfile: self.logfile,
            log_level: parse_startup_log_level(self.log_level)?,
            verbose: self.verbose,
            statefile: self.statefile,
            no_save_state: self.no_save_state,
            pidfile: self.pidfile,
            no_site_spawner: self.no_site_spawner,
            server_encoding: RequestServerEncoding::Bser,
            server_encoding_explicit: false,
            output_encoding: RequestOutputEncoding::Json,
            output_encoding_explicit: false,
            pretty: false,
            persistent: false,
            no_spawn: self.no_spawn,
            no_local: false,
        })
    }
}

impl TryFrom<DaemonArgs> for Args {
    type Error = anyhow::Error;

    fn try_from(args: DaemonArgs) -> Result<Self, Self::Error> {
        let unix_listener_path = match (args.sockname, args.unix_listener_path, args.inetd) {
            (Some(sockname), Some(unix_listener_path), _) if sockname != unix_listener_path => {
                anyhow::bail!(
                    "--sockname and --unix-listener-path must point to the same path when both are provided"
                )
            }
            (Some(sockname), _, _) => sockname,
            (_, Some(unix_listener_path), _) => unix_listener_path,
            (None, None, _) => default_socket_path(),
        };

        Ok(Self {
            foreground: args.foreground,
            inetd: args.inetd,
            no_site_spawner: args.no_site_spawner,
            unix_listener_path,
            named_pipe_path: select_named_pipe_path(args.named_pipe_path)?,
            logfile: args.logfile,
            log_level: parse_startup_log_level(args.log_level)?,
            verbose: args.verbose,
            statefile: args.statefile,
            no_save_state: args.no_save_state,
            pidfile: args.pidfile,
        })
    }
}

#[derive(Clone, Debug)]
pub struct Args {
    pub foreground: bool,
    pub inetd: bool,
    pub no_site_spawner: bool,
    pub unix_listener_path: PathBuf,
    pub named_pipe_path: Option<PathBuf>,
    pub logfile: Option<PathBuf>,
    pub log_level: Option<crate::logging::LogLevel>,
    pub verbose: bool,
    pub statefile: Option<PathBuf>,
    pub no_save_state: bool,
    pub pidfile: Option<PathBuf>,
}

impl Args {
    pub fn parse<I>(mut argv: I) -> anyhow::Result<Self>
    where
        I: Iterator<Item = String>,
    {
        let _bin = argv.next();
        let mut foreground = false;
        let mut inetd = false;
        let mut no_site_spawner = false;
        let mut no_spawn = false;
        let mut unix_listener_path = None;
        let mut named_pipe_path = None;
        let mut logfile = None;
        let mut log_level = None;
        let mut verbose = false;
        let mut statefile = None;
        let mut no_save_state = false;
        let mut pidfile = None;

        while let Some(arg) = argv.next() {
            if arg == FOREGROUND || arg == FOREGROUND_SHORT {
                foreground = true;
                continue;
            }
            if arg == INETD {
                inetd = true;
                continue;
            }
            if arg == NO_SITE_SPAWNER || arg == NO_SITE_SPAWNER_SHORT {
                no_site_spawner = true;
                continue;
            }
            if arg == NO_SPAWN {
                no_spawn = true;
                continue;
            }
            if arg == NO_SAVE_STATE || arg == NO_SAVE_STATE_SHORT {
                no_save_state = true;
                continue;
            }
            if arg == VERBOSE {
                verbose = true;
                continue;
            }
            if arg == UNIX_LISTENER_PATH || arg == UNIX_LISTENER_PATH_SHORT {
                let value = argv
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --unix-listener-path"))?;
                unix_listener_path = Some(PathBuf::from(value));
            } else if arg == SOCKNAME || arg == SOCKNAME_SHORT {
                let value = argv
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --sockname"))?;
                unix_listener_path = Some(PathBuf::from(value));
            } else if arg == NAMED_PIPE_PATH {
                let value = argv
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --named-pipe-path"))?;
                named_pipe_path = Some(PathBuf::from(value));
            } else if arg == LOGFILE || arg == LOGFILE_SHORT {
                let value = argv
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --logfile"))?;
                logfile = Some(PathBuf::from(value));
            } else if arg == STARTUP_LOG_LEVEL {
                let value = argv
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --log-level"))?;
                log_level = Some(parse_startup_log_level_value(&value)?);
            } else if arg == STATEFILE {
                let value = argv
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --statefile"))?;
                statefile = Some(PathBuf::from(value));
            } else if arg == PIDFILE {
                let value = argv
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("missing value for --pidfile"))?;
                pidfile = Some(PathBuf::from(value));
            } else if let Some(v) = arg.strip_prefix("--unix-listener-path=") {
                unix_listener_path = Some(PathBuf::from(v));
            } else if let Some(v) = arg.strip_prefix("--sockname=") {
                unix_listener_path = Some(PathBuf::from(v));
            } else if let Some(v) = arg.strip_prefix("--named-pipe-path=") {
                named_pipe_path = Some(PathBuf::from(v));
            } else if let Some(v) = arg.strip_prefix("--logfile=") {
                logfile = Some(PathBuf::from(v));
            } else if let Some(v) = arg.strip_prefix("--log-level=") {
                log_level = Some(parse_startup_log_level_value(v)?);
            } else if let Some(v) = arg.strip_prefix("--statefile=") {
                statefile = Some(PathBuf::from(v));
            } else if let Some(v) = arg.strip_prefix("--pidfile=") {
                pidfile = Some(PathBuf::from(v));
            } else {
                anyhow::bail!("unrecognized argument: {arg}");
            }
        }

        let unix_listener_path = match (unix_listener_path, inetd) {
            (Some(unix_listener_path), _) => unix_listener_path,
            (None, _) => default_socket_path(),
        };
        let named_pipe_path = select_named_pipe_path(named_pipe_path)?;
        let _ = no_spawn;
        Ok(Self {
            foreground,
            inetd,
            no_site_spawner,
            unix_listener_path,
            named_pipe_path,
            logfile,
            log_level,
            verbose,
            statefile,
            no_save_state,
            pidfile,
        })
    }
}

pub fn parse_compat_invocation<I, T>(iter: I) -> Option<anyhow::Result<Invocation>>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString>,
{
    let argv = iter.into_iter().map(Into::into).collect::<Vec<_>>();
    if argv.len() <= 1 {
        return None;
    }

    let mut positionals = Vec::new();
    let mut saw_daemon_flag = false;
    let mut server_encoding = RequestServerEncoding::Bser;
    let mut server_encoding_explicit = false;
    let mut output_encoding = RequestOutputEncoding::Json;
    let mut output_encoding_explicit = false;
    let mut pretty = false;
    let mut persistent = false;
    let mut no_spawn = false;
    let mut no_local = false;
    let mut json_stdin = false;
    let mut sockname = None;
    let mut named_pipe_path = None;
    let mut logfile = None;
    let mut log_level = None;
    let mut verbose = false;
    let mut statefile = None;
    let mut no_save_state = false;
    let mut pidfile = None;
    let mut no_site_spawner = false;
    let mut index = 1;

    while index < argv.len() {
        let arg = argv[index].to_string_lossy().into_owned();

        if arg == "--" {
            // A legacy `trigger` request uses `--` as part of its daemon
            // protocol arguments; other requests use it only to end CLI
            // option parsing.
            if positionals
                .first()
                .is_some_and(|command| command == "trigger")
            {
                positionals.push(arg);
            }
            positionals.extend(
                argv[index + 1..]
                    .iter()
                    .map(|arg| arg.to_string_lossy().into_owned()),
            );
            break;
        }

        if arg == PRETTY {
            pretty = true;
            index += 1;
            continue;
        }
        if arg == NO_PRETTY {
            pretty = false;
            index += 1;
            continue;
        }
        if arg == PERSISTENT || arg == PERSISTENT_SHORT {
            persistent = true;
            index += 1;
            continue;
        }
        if arg == NO_SPAWN {
            no_spawn = true;
            index += 1;
            continue;
        }
        if arg == NO_SITE_SPAWNER || arg == NO_SITE_SPAWNER_SHORT {
            no_site_spawner = true;
            index += 1;
            continue;
        }
        if arg == NO_LOCAL {
            no_local = true;
            index += 1;
            continue;
        }
        if arg == NO_SAVE_STATE || arg == NO_SAVE_STATE_SHORT {
            no_save_state = true;
            index += 1;
            continue;
        }
        if arg == JSON_COMMAND || arg == JSON_COMMAND_SHORT {
            json_stdin = true;
            index += 1;
            continue;
        }
        if arg == VERBOSE {
            verbose = true;
            index += 1;
            continue;
        }
        if arg == OUTPUT_ENCODING {
            let Some(value) = argv.get(index + 1) else {
                return Some(Err(anyhow::anyhow!("missing value for --output-encoding")));
            };
            match parse_output_encoding(&value.to_string_lossy()) {
                Ok(parsed) => {
                    output_encoding = parsed;
                    output_encoding_explicit = true;
                }
                Err(err) => return Some(Err(err)),
            }
            index += 2;
            continue;
        }
        if arg == SERVER_ENCODING {
            let Some(value) = argv.get(index + 1) else {
                return Some(Err(anyhow::anyhow!("missing value for --server-encoding")));
            };
            match parse_server_encoding(&value.to_string_lossy()) {
                Ok(parsed) => {
                    server_encoding = parsed;
                    server_encoding_explicit = true;
                }
                Err(err) => return Some(Err(err)),
            }
            index += 2;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--output-encoding=") {
            match parse_output_encoding(value) {
                Ok(parsed) => {
                    output_encoding = parsed;
                    output_encoding_explicit = true;
                }
                Err(err) => return Some(Err(err)),
            }
            index += 1;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--server-encoding=") {
            match parse_server_encoding(value) {
                Ok(parsed) => {
                    server_encoding = parsed;
                    server_encoding_explicit = true;
                }
                Err(err) => return Some(Err(err)),
            }
            index += 1;
            continue;
        }
        if arg == SOCKNAME || arg == SOCKNAME_SHORT {
            let Some(value) = argv.get(index + 1) else {
                return Some(Err(anyhow::anyhow!("missing value for --sockname")));
            };
            sockname = Some(PathBuf::from(value));
            index += 2;
            continue;
        }
        if arg == NAMED_PIPE_PATH {
            let Some(value) = argv.get(index + 1) else {
                return Some(Err(anyhow::anyhow!("missing value for --named-pipe-path")));
            };
            named_pipe_path = Some(PathBuf::from(value));
            index += 2;
            continue;
        }
        if arg == UNIX_LISTENER_PATH || arg == UNIX_LISTENER_PATH_SHORT {
            let Some(value) = argv.get(index + 1) else {
                return Some(Err(anyhow::anyhow!(
                    "missing value for --unix-listener-path"
                )));
            };
            sockname = Some(PathBuf::from(value));
            index += 2;
            continue;
        }
        if arg == LOGFILE || arg == LOGFILE_SHORT {
            let Some(value) = argv.get(index + 1) else {
                return Some(Err(anyhow::anyhow!("missing value for --logfile")));
            };
            logfile = Some(PathBuf::from(value));
            index += 2;
            continue;
        }
        if arg == STARTUP_LOG_LEVEL {
            let Some(value) = argv.get(index + 1) else {
                return Some(Err(anyhow::anyhow!("missing value for --log-level")));
            };
            match parse_startup_log_level_value(&value.to_string_lossy()) {
                Ok(parsed) => log_level = Some(parsed),
                Err(err) => return Some(Err(err)),
            }
            index += 2;
            continue;
        }
        if arg == STATEFILE {
            let Some(value) = argv.get(index + 1) else {
                return Some(Err(anyhow::anyhow!("missing value for --statefile")));
            };
            statefile = Some(PathBuf::from(value));
            index += 2;
            continue;
        }
        if arg == PIDFILE {
            let Some(value) = argv.get(index + 1) else {
                return Some(Err(anyhow::anyhow!("missing value for --pidfile")));
            };
            pidfile = Some(PathBuf::from(value));
            index += 2;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--sockname=") {
            sockname = Some(PathBuf::from(value));
            index += 1;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--named-pipe-path=") {
            named_pipe_path = Some(PathBuf::from(value));
            index += 1;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--unix-listener-path=") {
            sockname = Some(PathBuf::from(value));
            index += 1;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--logfile=") {
            logfile = Some(PathBuf::from(value));
            index += 1;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--log-level=") {
            match parse_startup_log_level_value(value) {
                Ok(parsed) => log_level = Some(parsed),
                Err(err) => return Some(Err(err)),
            }
            index += 1;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--statefile=") {
            statefile = Some(PathBuf::from(value));
            index += 1;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--pidfile=") {
            pidfile = Some(PathBuf::from(value));
            index += 1;
            continue;
        }

        let daemon_flag_value_arg = match arg.as_str() {
            FOREGROUND | FOREGROUND_SHORT | INETD | NO_SITE_SPAWNER | NO_SITE_SPAWNER_SHORT => {
                Some(0)
            }
            VERBOSE => Some(0),
            UNIX_LISTENER_PATH
            | UNIX_LISTENER_PATH_SHORT
            | SOCKNAME
            | SOCKNAME_SHORT
            | NAMED_PIPE_PATH
            | LOGFILE
            | LOGFILE_SHORT
            | STARTUP_LOG_LEVEL
            | STATEFILE
            | PIDFILE => Some(1),
            _ if arg.starts_with("--unix-listener-path=")
                || arg.starts_with("--sockname=")
                || arg.starts_with("--named-pipe-path=")
                || arg.starts_with("--logfile=")
                || arg.starts_with("--log-level=")
                || arg.starts_with("--statefile=")
                || arg.starts_with("--pidfile=") =>
            {
                Some(0)
            }
            _ => None,
        };
        if let Some(extra_args) = daemon_flag_value_arg {
            saw_daemon_flag = true;
            if index + extra_args >= argv.len() {
                return Some(Err(anyhow::anyhow!("missing value for {arg}")));
            }
            index += 1 + extra_args;
            continue;
        }

        if arg.starts_with('-') && !saw_daemon_flag {
            return None;
        }

        positionals.push(arg);
        index += 1;
    }

    let named_pipe_path = match select_named_pipe_path(named_pipe_path) {
        Ok(path) => path,
        Err(err) => return Some(Err(err)),
    };

    if saw_daemon_flag {
        if !positionals.is_empty() {
            return Some(Err(anyhow::anyhow!(
                "daemon flags cannot be combined with command requests"
            )));
        }

        let daemon_argv = argv
            .into_iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        return Some(Args::parse(daemon_argv.into_iter()).map(Invocation::Daemon));
    }

    if positionals.is_empty() {
        if json_stdin {
            if pretty && output_encoding != RequestOutputEncoding::Json {
                return Some(Err(anyhow::anyhow!(
                    "--pretty cannot be combined with non-JSON output encoding"
                )));
            }
            return Some(Ok(Invocation::Request(RequestCommand {
                command: String::new(),
                args: Vec::new(),
                json_stdin: true,
                sockname,
                named_pipe_path,
                logfile,
                log_level,
                verbose,
                statefile,
                no_save_state,
                pidfile,
                no_site_spawner,
                server_encoding,
                server_encoding_explicit,
                output_encoding,
                output_encoding_explicit,
                pretty,
                persistent,
                no_spawn,
                no_local,
            })));
        }
        return Some(Ok(Invocation::Request(RequestCommand {
            command: String::new(),
            args: Vec::new(),
            json_stdin: false,
            sockname,
            named_pipe_path,
            logfile,
            log_level,
            verbose,
            statefile,
            no_save_state,
            pidfile,
            no_site_spawner,
            server_encoding,
            server_encoding_explicit,
            output_encoding,
            output_encoding_explicit,
            pretty,
            persistent,
            no_spawn,
            no_local,
        })));
    }
    if matches!(positionals[0].as_str(), "audit" | "rage") {
        return None;
    }
    if json_stdin {
        return Some(Err(anyhow::anyhow!(
            "--json-command cannot be combined with positional request arguments"
        )));
    }
    if pretty && output_encoding != RequestOutputEncoding::Json {
        return Some(Err(anyhow::anyhow!(
            "--pretty cannot be combined with non-JSON output encoding"
        )));
    }

    Some(Ok(Invocation::Request(RequestCommand {
        command: positionals[0].clone(),
        args: positionals[1..].to_vec(),
        json_stdin: false,
        sockname,
        named_pipe_path,
        logfile,
        log_level,
        verbose,
        statefile,
        no_save_state,
        pidfile,
        no_site_spawner,
        server_encoding,
        server_encoding_explicit,
        output_encoding,
        output_encoding_explicit,
        pretty,
        persistent,
        no_spawn,
        no_local,
    })))
}

fn parse_output_encoding(value: &str) -> anyhow::Result<RequestOutputEncoding> {
    match value {
        "json" => Ok(RequestOutputEncoding::Json),
        "bser" => Ok(RequestOutputEncoding::Bser),
        "bser-v2" => Ok(RequestOutputEncoding::BserV2),
        _ => anyhow::bail!("Invalid encoding '{value}', use one of json, bser or bser-v2"),
    }
}

fn parse_server_encoding(value: &str) -> anyhow::Result<RequestServerEncoding> {
    match value {
        "json" => Ok(RequestServerEncoding::Json),
        "bser" => Ok(RequestServerEncoding::Bser),
        "bser-v2" => Ok(RequestServerEncoding::BserV2),
        _ => anyhow::bail!("Invalid encoding '{value}', use one of json, bser or bser-v2"),
    }
}

fn parse_startup_log_level(value: Option<u8>) -> anyhow::Result<Option<crate::logging::LogLevel>> {
    match value {
        Some(value) => crate::logging::LogLevel::from_startup_value(value)
            .map(Some)
            .ok_or_else(|| anyhow::anyhow!("invalid value for --log-level; use one of 0, 1 or 2")),
        None => Ok(None),
    }
}

fn parse_startup_log_level_value(value: &str) -> anyhow::Result<crate::logging::LogLevel> {
    let parsed = value
        .parse::<u8>()
        .map_err(|_| anyhow::anyhow!("invalid value for --log-level; use one of 0, 1 or 2"))?;
    crate::logging::LogLevel::from_startup_value(parsed)
        .ok_or_else(|| anyhow::anyhow!("invalid value for --log-level; use one of 0, 1 or 2"))
}

#[cfg(unix)]
fn default_socket_path() -> PathBuf {
    let runtime_dir = if let Some(path) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) {
        path.join("watchman")
    } else {
        std::env::temp_dir().join(format!("watchman-{}", unsafe { libc::geteuid() }))
    };

    runtime_dir.join(format!("watchman-{}.sock", unsafe { libc::geteuid() }))
}

#[cfg(not(unix))]
fn default_socket_path() -> PathBuf {
    PathBuf::new()
}

fn select_named_pipe_path(named_pipe_path: Option<PathBuf>) -> anyhow::Result<Option<PathBuf>> {
    #[cfg(windows)]
    {
        // Match upstream Watchman: every Windows user gets a stable default pipe,
        // so requests and daemon startup work without --named-pipe-path.
        Ok(Some(match named_pipe_path {
            Some(path) => path,
            None => default_named_pipe_path()?,
        }))
    }

    #[cfg(not(windows))]
    {
        Ok(named_pipe_path)
    }
}

#[cfg(windows)]
pub fn default_named_pipe_path() -> anyhow::Result<PathBuf> {
    use winapi::shared::minwindef::DWORD;
    use winapi::um::winbase::GetUserNameW;

    // GetUserNameW returns the local account name, unlike USERNAME which can
    // contain a domain-qualified value. This is the identity upstream uses.
    let mut username = [0_u16; 256];
    let mut length = username.len() as DWORD;
    // SAFETY: `username` is writable for `length` UTF-16 code units, and
    // `length` points to valid initialized storage as required by GetUserNameW.
    let success = unsafe { GetUserNameW(username.as_mut_ptr(), &mut length) };
    if success == 0 || length == 0 {
        return Err(std::io::Error::last_os_error()).context("getting the Windows user name");
    }

    let username = String::from_utf16(&username[..length as usize - 1])
        .context("decoding the Windows user name")?;
    Ok(PathBuf::from(format!(r"\\.\pipe\watchman-{username}")))
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::PathBuf;
    use std::sync::{Mutex, OnceLock};

    use super::Args;
    use super::Cli;
    use super::Command;
    use super::Invocation;
    use super::RequestOutputEncoding;
    use super::RequestServerEncoding;
    use super::parse_compat_invocation;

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
    fn parse_accepts_upstream_short_daemon_aliases() {
        let args = Args::parse(
            [
                "watchman",
                "-f",
                "-u",
                "/tmp/watchman.sock",
                "-o",
                "/tmp/watchman.log",
            ]
            .into_iter()
            .map(str::to_string),
        )
        .expect("short daemon aliases should parse");

        assert!(args.foreground);
        assert_eq!(args.unix_listener_path, PathBuf::from("/tmp/watchman.sock"));
        assert_eq!(args.logfile, Some(PathBuf::from("/tmp/watchman.log")));
    }

    #[test]
    fn parse_accepts_inetd_daemon_argument() {
        let args = Args::parse(
            [
                "watchman",
                "--foreground",
                "--inetd",
                "--unix-listener-path=/tmp/watchman.sock",
            ]
            .into_iter()
            .map(str::to_string),
        )
        .expect("inetd daemon args should parse");

        assert!(args.foreground);
        assert!(args.inetd);
        assert_eq!(args.unix_listener_path, PathBuf::from("/tmp/watchman.sock"));
    }

    #[test]
    fn parse_accepts_no_site_spawner_daemon_argument() {
        let args = Args::parse(
            [
                "watchman",
                "--foreground",
                "-S",
                "--unix-listener-path=/tmp/watchman.sock",
            ]
            .into_iter()
            .map(str::to_string),
        )
        .expect("no-site-spawner daemon args should parse");

        assert!(args.foreground);
        assert!(args.no_site_spawner);
        assert_eq!(args.unix_listener_path, PathBuf::from("/tmp/watchman.sock"));
    }

    #[test]
    fn parse_accepts_no_save_state_flag_and_short_alias() {
        let long = Args::parse(
            [
                "watchman",
                "--foreground",
                "--unix-listener-path=/tmp/watchman.sock",
                "--no-save-state",
            ]
            .into_iter()
            .map(str::to_string),
        )
        .expect("long no-save-state flag should parse");
        assert!(long.no_save_state);

        let short = Args::parse(
            ["watchman", "-n", "--unix-listener-path=/tmp/watchman.sock"]
                .into_iter()
                .map(str::to_string),
        )
        .expect("short no-save-state flag should parse");
        assert!(short.no_save_state);
    }

    #[test]
    fn parse_accepts_sockname_alias() {
        let args = Args::parse(
            ["watchman", "--foreground", "--sockname=/tmp/watchman.sock"]
                .into_iter()
                .map(str::to_string),
        )
        .expect("sockname alias should parse");

        assert!(args.foreground);
        assert_eq!(args.unix_listener_path, PathBuf::from("/tmp/watchman.sock"));
    }

    #[test]
    fn parse_accepts_split_style_sockname_alias_and_value_flags() {
        let args = Args::parse(
            [
                "watchman",
                "--foreground",
                "--sockname",
                "/tmp/watchman.sock",
                "--logfile",
                "/tmp/watchman.log",
            ]
            .into_iter()
            .map(str::to_string),
        )
        .expect("split-style daemon flags should parse");

        assert!(args.foreground);
        assert_eq!(args.unix_listener_path, PathBuf::from("/tmp/watchman.sock"));
        assert_eq!(args.logfile, Some(PathBuf::from("/tmp/watchman.log")));
    }

    #[test]
    fn parse_accepts_startup_log_level() {
        let args = Args::parse(
            [
                "watchman",
                "--foreground",
                "--unix-listener-path=/tmp/watchman.sock",
                "--log-level=2",
            ]
            .into_iter()
            .map(str::to_string),
        )
        .expect("startup log level should parse");

        assert_eq!(args.log_level, Some(crate::logging::LogLevel::Debug));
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
    fn cli_without_command_defaults_to_null_request() {
        let cli = Cli::from_iter_safe(["watchman"]).expect("empty cli should parse");

        let Invocation::Request(request) = cli
            .into_invocation()
            .expect("empty cli should become a null request")
        else {
            panic!("expected request invocation");
        };

        assert!(request.command.is_empty());
        assert!(request.args.is_empty());
    }

    #[test]
    fn cli_parses_sockname_alias_without_fallback() {
        let cli = Cli::from_iter_safe([
            "watchman",
            "--foreground",
            "--sockname",
            "/tmp/watchman.sock",
            "--logfile",
            "/tmp/watchman.log",
        ])
        .expect("sockname alias should parse through the primary CLI parser");

        let Invocation::Daemon(args) = cli
            .into_invocation()
            .expect("daemon invocation should work")
        else {
            panic!("expected daemon invocation");
        };

        assert!(args.foreground);
        assert_eq!(args.unix_listener_path, PathBuf::from("/tmp/watchman.sock"));
        assert_eq!(args.logfile, Some(PathBuf::from("/tmp/watchman.log")));
    }

    #[cfg(unix)]
    #[test]
    fn cli_preserves_non_utf8_daemon_paths() {
        use std::os::unix::ffi::OsStringExt;

        let socket = OsString::from_vec(b"/tmp/watchman-\xff.sock".to_vec());
        let cli = Cli::from_iter_safe([
            OsString::from("watchman"),
            OsString::from("--foreground"),
            OsString::from("--sockname"),
            socket.clone(),
        ])
        .expect("non-UTF-8 socket paths should parse");

        let Invocation::Daemon(args) = cli
            .into_invocation()
            .expect("daemon invocation should work")
        else {
            panic!("expected daemon invocation");
        };

        assert_eq!(args.unix_listener_path.as_os_str(), socket);
    }

    #[test]
    fn cli_parses_bare_sockname_alias_as_null_request() {
        let cli = Cli::from_iter_safe(["watchman", "--sockname", "/tmp/watchman.sock"])
            .expect("sockname-only cli should parse");

        let Invocation::Request(request) = cli
            .into_invocation()
            .expect("sockname-only cli should become a null request")
        else {
            panic!("expected request invocation");
        };

        assert!(request.command.is_empty());
        assert_eq!(request.sockname, Some(PathBuf::from("/tmp/watchman.sock")));
    }

    #[test]
    fn cli_parses_upstream_short_daemon_aliases_without_fallback() {
        let cli = Cli::from_iter_safe([
            "watchman",
            "-f",
            "-u",
            "/tmp/watchman.sock",
            "-o",
            "/tmp/watchman.log",
        ])
        .expect("short daemon aliases should parse through the primary CLI parser");

        let Invocation::Daemon(args) = cli
            .into_invocation()
            .expect("daemon invocation should work")
        else {
            panic!("expected daemon invocation");
        };

        assert!(args.foreground);
        assert_eq!(args.unix_listener_path, PathBuf::from("/tmp/watchman.sock"));
        assert_eq!(args.logfile, Some(PathBuf::from("/tmp/watchman.log")));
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
    fn cli_parses_diag_subcommand() {
        let cli = Cli::from_iter_safe(["watchman", "diag"]).expect("diag subcommand should parse");

        let Invocation::Command(Command::Diag(_)) =
            cli.into_invocation().expect("diag invocation should work")
        else {
            panic!("expected diag command invocation");
        };
    }

    #[test]
    fn cli_parses_diag_subcommand_overrides() {
        let cli = Cli::from_iter_safe([
            "watchman",
            "diag",
            "--socket",
            "/tmp/watchman.sock",
            "--watchman-cli-path",
            "/tmp/watchman-cli",
        ])
        .expect("diag overrides should parse");

        let Invocation::Command(Command::Diag(cmd)) =
            cli.into_invocation().expect("diag invocation should work")
        else {
            panic!("expected diag command invocation");
        };

        assert_eq!(
            cmd.socket_override(),
            Some(PathBuf::from("/tmp/watchman.sock")).as_deref()
        );
        assert_eq!(
            cmd.watchman_cli_path_override(),
            Some(PathBuf::from("/tmp/watchman-cli")).as_deref()
        );
    }

    #[test]
    fn cli_recognizes_diag_help() {
        let err = Cli::from_iter_safe(["watchman", "diag", "--help"])
            .expect_err("diag help should be recognized");

        assert!(err.to_string().contains("watchman diag"));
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
    fn parse_accepts_named_pipe_path_for_compatibility() {
        let args = Args::parse(
            [
                "watchman",
                "--unix-listener-path=/tmp/watchman.sock",
                "--named-pipe-path=\\\\.\\pipe\\watchman",
            ]
            .into_iter()
            .map(str::to_string),
        )
        .expect("named pipe path should be accepted for compatibility");

        assert_eq!(
            args.named_pipe_path,
            Some(PathBuf::from("\\\\.\\pipe\\watchman"))
        );
    }

    #[cfg(windows)]
    #[test]
    fn parse_preserves_explicit_named_pipe_path_on_windows() {
        let args = Args::parse(
            [
                "watchman",
                "--foreground",
                r"--named-pipe-path=\\.\pipe\watchman-explicit-test",
            ]
            .into_iter()
            .map(str::to_string),
        )
        .expect("explicit named pipe path should be accepted");

        assert_eq!(
            args.named_pipe_path,
            Some(PathBuf::from(r"\\.\pipe\watchman-explicit-test"))
        );
    }

    #[test]
    fn compat_parser_recognizes_request_mode() {
        let Some(Ok(Invocation::Request(request))) =
            parse_compat_invocation(["watchman", "--output-encoding", "bser-v2", "get-sockname"])
        else {
            panic!("expected request invocation");
        };

        assert_eq!(request.command, "get-sockname");
        assert_eq!(request.server_encoding, RequestServerEncoding::Bser);
        assert!(!request.server_encoding_explicit);
        assert_eq!(request.output_encoding, RequestOutputEncoding::BserV2);
        assert!(request.output_encoding_explicit);
        assert!(!request.pretty);
        assert!(!request.persistent);
        assert!(!request.no_spawn);
        assert!(!request.no_local);
    }

    #[test]
    fn compat_parser_accepts_upstream_bser_output_encoding_alias() {
        let Some(Ok(Invocation::Request(request))) =
            parse_compat_invocation(["watchman", "--output-encoding", "bser", "get-sockname"])
        else {
            panic!("expected request invocation");
        };

        assert_eq!(request.command, "get-sockname");
        assert_eq!(request.server_encoding, RequestServerEncoding::Bser);
        assert_eq!(request.output_encoding, RequestOutputEncoding::Bser);
        assert!(request.output_encoding_explicit);
    }

    #[test]
    fn compat_parser_accepts_server_encoding_flag() {
        let Some(Ok(Invocation::Request(request))) =
            parse_compat_invocation(["watchman", "--server-encoding", "json", "get-sockname"])
        else {
            panic!("expected request invocation");
        };

        assert_eq!(request.command, "get-sockname");
        assert_eq!(request.server_encoding, RequestServerEncoding::Json);
        assert!(request.server_encoding_explicit);
    }

    #[test]
    fn compat_parser_rejects_bser_v1_output_encoding() {
        let Some(Err(err)) =
            parse_compat_invocation(["watchman", "--output-encoding", "bser-v1", "get-sockname"])
        else {
            panic!("expected request parse error");
        };

        assert_eq!(
            err.to_string(),
            "Invalid encoding 'bser-v1', use one of json, bser or bser-v2"
        );
    }

    #[test]
    fn compat_parser_treats_no_spawn_as_request_flag() {
        let Some(Ok(Invocation::Request(request))) =
            parse_compat_invocation(["watchman", "--no-spawn", "get-sockname"])
        else {
            panic!("expected request invocation");
        };

        assert_eq!(request.command, "get-sockname");
        assert!(request.no_spawn);
        assert!(!request.no_local);
    }

    #[test]
    fn compat_parser_accepts_spawn_affecting_daemon_flags_for_requests() {
        let Some(Ok(Invocation::Request(request))) = parse_compat_invocation([
            "watchman",
            "-S",
            "-n",
            "--sockname",
            "/tmp/watchman.sock",
            "--named-pipe-path",
            "\\\\.\\pipe\\watchman",
            "--logfile",
            "/tmp/watchman.log",
            "--statefile",
            "/tmp/watchman.state",
            "--pidfile",
            "/tmp/watchman.pid",
            "get-sockname",
        ]) else {
            panic!("expected request invocation");
        };

        assert_eq!(request.command, "get-sockname");
        assert!(request.no_site_spawner);
        assert!(request.no_save_state);
        assert_eq!(request.sockname, Some(PathBuf::from("/tmp/watchman.sock")));
        assert_eq!(
            request.named_pipe_path,
            Some(PathBuf::from("\\\\.\\pipe\\watchman"))
        );
        assert_eq!(request.logfile, Some(PathBuf::from("/tmp/watchman.log")));
        assert_eq!(
            request.statefile,
            Some(PathBuf::from("/tmp/watchman.state"))
        );
        assert_eq!(request.pidfile, Some(PathBuf::from("/tmp/watchman.pid")));
    }

    #[test]
    fn compat_parser_accepts_startup_log_level_for_requests() {
        let Some(Ok(Invocation::Request(request))) =
            parse_compat_invocation(["watchman", "--log-level=2", "get-sockname"])
        else {
            panic!("expected request invocation");
        };

        assert_eq!(request.command, "get-sockname");
        assert_eq!(request.log_level, Some(crate::logging::LogLevel::Debug));
    }

    #[test]
    fn compat_parser_accepts_upstream_short_request_aliases() {
        let Some(Ok(Invocation::Request(request))) = parse_compat_invocation([
            "watchman",
            "-U",
            "/tmp/watchman.sock",
            "-o",
            "/tmp/watchman.log",
            "get-sockname",
        ]) else {
            panic!("expected request invocation");
        };

        assert_eq!(request.command, "get-sockname");
        assert_eq!(request.sockname, Some(PathBuf::from("/tmp/watchman.sock")));
        assert_eq!(request.logfile, Some(PathBuf::from("/tmp/watchman.log")));
    }

    #[test]
    fn compat_parser_accepts_no_pretty_flag() {
        let Some(Ok(Invocation::Request(request))) =
            parse_compat_invocation(["watchman", "--no-pretty", "get-sockname"])
        else {
            panic!("expected request invocation");
        };

        assert_eq!(request.command, "get-sockname");
        assert!(!request.pretty);
    }

    #[test]
    fn compat_parser_treats_no_local_as_request_flag() {
        let Some(Ok(Invocation::Request(request))) =
            parse_compat_invocation(["watchman", "--no-local", "get-sockname"])
        else {
            panic!("expected request invocation");
        };

        assert_eq!(request.command, "get-sockname");
        assert!(request.no_local);
    }

    #[test]
    fn compat_parser_treats_persistent_as_request_flag() {
        let Some(Ok(Invocation::Request(request))) =
            parse_compat_invocation(["watchman", "--persistent", "get-sockname"])
        else {
            panic!("expected request invocation");
        };

        assert_eq!(request.command, "get-sockname");
        assert!(request.persistent);
    }

    #[test]
    fn compat_parser_treats_short_persistent_as_request_flag() {
        let Some(Ok(Invocation::Request(request))) =
            parse_compat_invocation(["watchman", "-p", "get-sockname"])
        else {
            panic!("expected request invocation");
        };

        assert_eq!(request.command, "get-sockname");
        assert!(request.persistent);
    }

    #[test]
    fn compat_parser_recognizes_json_command_mode() {
        let Some(Ok(Invocation::Request(request))) =
            parse_compat_invocation(["watchman", "-j", "--sockname", "/tmp/watchman.sock"])
        else {
            panic!("expected request invocation");
        };

        assert!(request.json_stdin);
        assert!(request.command.is_empty());
        assert!(request.args.is_empty());
        assert_eq!(request.sockname, Some(PathBuf::from("/tmp/watchman.sock")));
    }

    #[test]
    fn compat_parser_stops_parsing_options_at_end_of_options() {
        let Some(Ok(Invocation::Request(request))) =
            parse_compat_invocation(["watchman", "--no-spawn", "get-sockname", "--", "--pretty"])
        else {
            panic!("expected request invocation");
        };

        assert!(request.no_spawn);
        assert_eq!(request.command, "get-sockname");
        assert_eq!(request.args, ["--pretty"]);
        assert!(!request.pretty);
    }

    #[test]
    fn compat_parser_preserves_legacy_trigger_separator() {
        let Some(Ok(Invocation::Request(request))) = parse_compat_invocation([
            "watchman",
            "trigger",
            "/tmp/root",
            "legacy",
            "*.rs",
            "--",
            "echo",
            "ok",
        ]) else {
            panic!("expected request invocation");
        };

        assert_eq!(request.command, "trigger");
        assert_eq!(
            request.args,
            ["/tmp/root", "legacy", "*.rs", "--", "echo", "ok"]
        );
    }

    #[test]
    fn compat_parser_routes_sockname_daemon_startup() {
        let Some(Ok(Invocation::Daemon(args))) =
            parse_compat_invocation(["watchman", "--foreground", "--sockname=/tmp/watchman.sock"])
        else {
            panic!("expected daemon invocation");
        };

        assert!(args.foreground);
        assert_eq!(args.unix_listener_path, PathBuf::from("/tmp/watchman.sock"));
    }

    #[test]
    fn compat_parser_routes_upstream_short_daemon_aliases() {
        let Some(Ok(Invocation::Daemon(args))) =
            parse_compat_invocation(["watchman", "-f", "-u", "/tmp/watchman.sock"])
        else {
            panic!("expected daemon invocation");
        };

        assert!(args.foreground);
        assert_eq!(args.unix_listener_path, PathBuf::from("/tmp/watchman.sock"));
    }

    #[test]
    fn compat_parser_routes_split_style_sockname_daemon_startup() {
        let Some(Ok(Invocation::Daemon(args))) = parse_compat_invocation([
            "watchman",
            "--foreground",
            "--sockname",
            "/tmp/watchman.sock",
            "--logfile",
            "/tmp/watchman.log",
        ]) else {
            panic!("expected daemon invocation");
        };

        assert!(args.foreground);
        assert_eq!(args.unix_listener_path, PathBuf::from("/tmp/watchman.sock"));
        assert_eq!(args.logfile, Some(PathBuf::from("/tmp/watchman.log")));
    }

    #[test]
    fn compat_parser_routes_bare_sockname_alias_to_null_request() {
        let Some(Ok(Invocation::Request(request))) =
            parse_compat_invocation(["watchman", "--sockname=/tmp/watchman.sock"])
        else {
            panic!("expected request invocation");
        };

        assert!(request.command.is_empty());
        assert_eq!(request.sockname, Some(PathBuf::from("/tmp/watchman.sock")));
    }

    struct EnvVarGuard {
        key: &'static str,
        old: Option<OsString>,
    }

    impl EnvVarGuard {
        fn set<K: AsRef<std::ffi::OsStr>>(key: &'static str, value: K) -> Self {
            let old = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, old }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            match self.old.as_ref() {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }

    fn env_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn parse_foreground_defaults_socket_path_when_omitted() {
        let _guard = env_test_lock();
        let runtime_dir = std::env::temp_dir().join("watchman-args-default-sock");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        {
            let _runtime_dir_guard = EnvVarGuard::set("XDG_RUNTIME_DIR", &runtime_dir);

            let args = Args::parse(["watchman", "--foreground"].into_iter().map(str::to_string))
                .expect("foreground startup should default the socket path");

            assert_eq!(args.unix_listener_path, super::default_socket_path());
        }

        let _ = std::fs::remove_dir_all(&runtime_dir);
    }

    #[test]
    fn cli_foreground_without_socket_becomes_daemon_with_default_socket() {
        let _guard = env_test_lock();
        let runtime_dir = std::env::temp_dir().join("watchman-cli-default-sock");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        {
            let _runtime_dir_guard = EnvVarGuard::set("XDG_RUNTIME_DIR", &runtime_dir);

            let cli = Cli::from_iter_safe(["watchman", "--foreground"]).unwrap();
            let Invocation::Daemon(args) = cli.into_invocation().unwrap() else {
                panic!("expected daemon invocation");
            };

            assert_eq!(args.unix_listener_path, super::default_socket_path());
        }

        let _ = std::fs::remove_dir_all(&runtime_dir);
    }

    #[cfg(windows)]
    #[test]
    fn parse_selects_upstream_default_named_pipe_path_on_windows() {
        let args = Args::parse(["watchman", "--foreground"].into_iter().map(str::to_string))
            .expect("foreground startup should default the named pipe path");

        assert_eq!(
            args.named_pipe_path,
            Some(super::default_named_pipe_path().expect("Windows user name should be available"))
        );
    }
}
