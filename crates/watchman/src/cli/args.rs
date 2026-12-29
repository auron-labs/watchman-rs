/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::error::Error as _;
use std::ffi::OsString;
use std::path::PathBuf;

use clap::error::{ContextKind, ErrorKind};
use clap::{ArgAction, Args as ClapArgs, CommandFactory, Parser, Subcommand};

use super::audit::AuditCmd;
use super::diag::{DiagCmd, RageCmd};
use crate::daemon::DaemonOptions;
use crate::logging::LogLevel;
use crate::wire_codec::Encoding;
use watchman_client::{Connector, Endpoint};

#[derive(Debug, Subcommand)]
pub enum Command {
    #[command(about = "Audit Watchman's in-memory database with the filesystem")]
    Audit(AuditCmd),
    #[command(about = "Collect a diagnostic report from the running Watchman service")]
    Diag(DiagCmd),
    #[command(about = "Legacy diagnostic command; use `watchman diag` for shareable diagnostics")]
    Rage(RageCmd),
}

#[derive(Debug)]
pub enum Invocation {
    Daemon(DaemonOptions),
    Command(Command),
    Request(RequestCommand),
}

/// A client request: the command line `watchman [OPTIONS] COMMAND [ARGS...]`,
/// or `watchman [OPTIONS] -j` with the request on stdin.
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is an independent command-line switch"
)]
#[derive(Clone, Debug)]
pub struct RequestCommand {
    /// The command name and its arguments, empty for the null request.
    pub words: Vec<String>,
    pub json_stdin: bool,
    /// The listener path named by `--sockname` or `--unix-listener-path`.
    pub sockname: Option<PathBuf>,
    /// The flags a daemon spawned for this request is started with.
    pub daemon: DaemonArgs,
    pub server_encoding: Option<Encoding>,
    pub output_encoding: Option<Encoding>,
    pub pretty: bool,
    pub persistent: bool,
    pub no_local: bool,
}

/// The client, the daemon and the diagnostic commands share one grammar:
/// `watchman audit|diag|rage ...` runs a subcommand, anything else is a
/// daemon start or a request. A request's options may appear before or after
/// its command, and everything after `--` is request data.
#[derive(Parser, Debug)]
#[command(
    about = "Watchman client, daemon, and diagnostic commands",
    override_usage = "watchman [OPTIONS] COMMAND [ARGS...]\n       watchman [OPTIONS] -j < request.json\n       watchman [OPTIONS] --foreground\n       watchman audit|diag|rage [OPTIONS]",
    args_conflicts_with_subcommands = true,
    disable_help_subcommand = true,
    args_override_self = true,
    disable_version_flag = true,
    version
)]
pub struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    #[command(flatten)]
    daemon: DaemonArgs,

    #[command(flatten)]
    client: ClientArgs,

    #[arg(value_name = "COMMAND", help = "The request command and its arguments")]
    request: Vec<OsString>,

    #[arg(last = true, value_name = "ARGS", hide = true)]
    after_separator: Vec<OsString>,

    #[arg(
        short = 'v',
        long = "version",
        action = ArgAction::Version,
        help = "Print version"
    )]
    version: Option<bool>,
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is an independent command-line switch"
)]
#[derive(Clone, Debug, Default, PartialEq, ClapArgs)]
pub struct DaemonArgs {
    #[arg(
        short = 'f',
        long = "foreground",
        help = "Run the daemon in the foreground"
    )]
    foreground: bool,

    #[arg(long = "inetd", help = "Serve the listener inherited from the parent")]
    inetd: bool,

    #[arg(short = 'S', long = "no-site-spawner")]
    no_site_spawner: bool,

    #[arg(long = "no-spawn", help = "Do not start a daemon if none is reachable")]
    pub(crate) no_spawn: bool,

    #[arg(short = 'U', long = "sockname")]
    sockname: Option<PathBuf>,

    #[arg(short = 'u', long = "unix-listener-path")]
    unix_listener_path: Option<PathBuf>,

    #[arg(long = "named-pipe-path")]
    pub(crate) named_pipe_path: Option<PathBuf>,

    #[arg(short = 'o', long = "logfile")]
    logfile: Option<PathBuf>,

    #[arg(long = "log-level", value_parser = parse_startup_log_level)]
    log_level: Option<LogLevel>,

    #[arg(long = "verbose")]
    verbose: bool,

    #[arg(long = "statefile")]
    statefile: Option<PathBuf>,

    #[arg(short = 'n', long = "no-save-state")]
    no_save_state: bool,

    #[arg(long = "pidfile")]
    pidfile: Option<PathBuf>,
}

/// Client-only flags. The encodings stay as text so an invalid value is
/// reported as a request error (exit status 64) rather than a clap usage error.
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is an independent command-line switch"
)]
#[derive(Clone, Debug, Default, PartialEq, ClapArgs)]
struct ClientArgs {
    #[arg(
        short = 'j',
        long = "json-command",
        help = "Read one JSON array or BSER request from stdin"
    )]
    json_command: bool,

    #[arg(short = 'p', long = "persistent", help = "Wait for further responses")]
    persistent: bool,

    #[arg(
        long = "pretty",
        overrides_with = "no_pretty",
        help = "Pretty print JSON output"
    )]
    pretty: bool,

    #[arg(
        long = "no-pretty",
        overrides_with = "pretty",
        help = "Use compact JSON output; overrides --pretty"
    )]
    no_pretty: bool,

    #[arg(
        long = "no-local",
        help = "Disable local fallback when --no-spawn is set"
    )]
    no_local: bool,

    #[arg(
        long = "server-encoding",
        value_name = "FORMAT",
        help = "Server encoding: json, bser (default), bser-v2"
    )]
    server_encoding: Option<String>,

    #[arg(
        long = "output-encoding",
        value_name = "FORMAT",
        help = "Output encoding: json (default), bser, bser-v2"
    )]
    output_encoding: Option<String>,
}

/// Why an argv is not an [`Invocation`].
#[derive(Debug)]
pub enum ParseError {
    /// An invalid request or daemon flag value, which exits with `EX_USAGE`.
    Usage(anyhow::Error),
    /// clap's own report: help, version, or any other usage error.
    Clap(clap::Error),
}

pub fn parse_invocation<I, T>(argv: I) -> Result<Invocation, ParseError>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let cli = Cli::try_parse_from(argv).map_err(|err| {
        if is_flag_value_error(&err) {
            ParseError::Usage(flag_value_error(&err))
        } else {
            ParseError::Clap(err)
        }
    })?;
    if let Some(err) = cli.misplaced_subcommand() {
        return Err(ParseError::Clap(err));
    }
    cli.into_invocation().map_err(ParseError::Usage)
}

impl Cli {
    /// The first request word, which names a subcommand only when it directly
    /// follows the program name; clap does not read one after an option.
    fn first_word(&self) -> Option<&str> {
        self.request
            .first()
            .or(self.after_separator.first())
            .and_then(|word| word.to_str())
    }

    /// `audit` and `rage` take their own options, so they are not requests
    /// even when something precedes them. `diag` is also a request name.
    fn misplaced_subcommand(&self) -> Option<clap::Error> {
        let word = self
            .first_word()
            .filter(|word| matches!(*word, "audit" | "rage"))?;
        let daemon_flags_only = self.client == ClientArgs::default()
            && self.after_separator.is_empty()
            && self.daemon != DaemonArgs::default();
        if daemon_flags_only {
            return None;
        }
        Some(Cli::command().error(
            ErrorKind::InvalidSubcommand,
            format!("subcommand '{word}' must come before any options"),
        ))
    }

    fn into_invocation(self) -> anyhow::Result<Invocation> {
        let Self {
            command,
            daemon,
            client,
            request,
            after_separator,
            version: _,
        } = self;
        if let Some(command) = command {
            return Ok(Invocation::Command(command));
        }

        let mut words = request
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        // A legacy `trigger` request sends `--` to the daemon as one of its own
        // arguments; any other request uses it only to end option parsing.
        if !after_separator.is_empty() && words.first().is_some_and(|word| word == "trigger") {
            words.push("--".to_string());
        }
        words.extend(
            after_separator
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned()),
        );

        if daemon != DaemonArgs::default()
            && client == ClientArgs::default()
            && after_separator.is_empty()
            && words
                .first()
                .is_some_and(|word| Cli::command().find_subcommand(word).is_some())
        {
            anyhow::bail!("daemon flags cannot be combined with subcommands");
        }

        if daemon.foreground || daemon.inetd {
            if !words.is_empty() {
                anyhow::bail!("daemon flags cannot be combined with command requests");
            }
            if client != ClientArgs::default() {
                anyhow::bail!("daemon flags cannot be combined with client options");
            }
            return Ok(Invocation::Daemon(daemon.to_args()?));
        }
        if client.json_command && !words.is_empty() {
            anyhow::bail!("--json-command cannot be combined with positional request arguments");
        }

        let server_encoding = parse_encoding(client.server_encoding.as_deref())?;
        let output_encoding = parse_encoding(client.output_encoding.as_deref())?;
        if client.pretty && output_encoding.is_some_and(|encoding| encoding != Encoding::Json) {
            anyhow::bail!("--pretty cannot be combined with non-JSON output encoding");
        }
        Ok(Invocation::Request(RequestCommand {
            words,
            json_stdin: client.json_command,
            sockname: daemon.listener_path()?,
            daemon,
            server_encoding,
            output_encoding,
            pretty: client.pretty,
            persistent: client.persistent,
            no_local: client.no_local,
        }))
    }
}

impl DaemonArgs {
    /// `--sockname` and `--unix-listener-path` are aliases for one path.
    fn listener_path(&self) -> anyhow::Result<Option<PathBuf>> {
        match (&self.sockname, &self.unix_listener_path) {
            (Some(sockname), Some(unix_listener_path)) if sockname != unix_listener_path => {
                anyhow::bail!(
                    "--sockname and --unix-listener-path must point to the same path when both are provided"
                )
            }
            (sockname, unix_listener_path) => {
                Ok(sockname.clone().or_else(|| unix_listener_path.clone()))
            }
        }
    }

    /// The arguments of the daemon these flags start.
    fn to_args(&self) -> anyhow::Result<DaemonOptions> {
        #[cfg(unix)]
        let listener = self
            .listener_path()?
            .unwrap_or_else(crate::daemon::default_socket_path);
        // Match upstream Watchman: every Windows user gets a stable default
        // pipe, so requests and daemon startup work without --named-pipe-path.
        #[cfg(windows)]
        let listener = match &self.named_pipe_path {
            Some(path) => path.clone(),
            None => crate::daemon::default_named_pipe_path()?,
        };
        Ok(self.args(listener))
    }

    /// The arguments of a background daemon listening on `endpoint`: the
    /// socket path on Unix, the pipe path on Windows.
    pub(crate) fn spawn_args(&self, endpoint: PathBuf) -> DaemonOptions {
        DaemonOptions {
            foreground: false,
            inetd: false,
            ..self.args(endpoint)
        }
    }

    fn args(&self, listener: PathBuf) -> DaemonOptions {
        DaemonOptions {
            foreground: self.foreground,
            inetd: self.inetd,
            no_site_spawner: self.no_site_spawner,
            listener,
            logfile: self.logfile.clone(),
            log_level: self.log_level,
            verbose: self.verbose,
            statefile: self.statefile.clone(),
            no_save_state: self.no_save_state,
            pidfile: self.pidfile.clone(),
        }
    }
}

#[derive(ClapArgs, Debug)]
pub struct ConnectorArgs {
    #[arg(long = "socket")]
    pub(crate) socket: Option<PathBuf>,

    #[arg(long = "watchman-cli-path")]
    pub(crate) watchman_cli_path: Option<PathBuf>,
}

impl ConnectorArgs {
    pub(crate) fn connector(&self) -> Connector {
        let mut connector = Connector::new();
        if let Some(socket) = self.socket.as_deref() {
            connector = connector.endpoint(Endpoint::from_path(socket));
        }
        if let Some(path) = self.watchman_cli_path.as_deref() {
            connector = connector.watchman_cli_path(path);
        }
        connector
    }
}

/// Errors in a flag's value are request errors (exit status 64), unless the
/// flag belongs to a subcommand, whose own parser reports it.
fn is_flag_value_error(err: &clap::Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::InvalidValue | ErrorKind::ValueValidation | ErrorKind::NoEquals
    ) && invalid_flag(err).is_some_and(|flag| {
        Cli::command().get_arguments().any(|arg| {
            arg.get_long()
                .is_some_and(|long| flag == format!("--{long}"))
        })
    })
}

fn invalid_flag(err: &clap::Error) -> Option<String> {
    err.get(ContextKind::InvalidArg)
        .and_then(|arg| arg.to_string().split_whitespace().next().map(str::to_owned))
}

fn flag_value_error(err: &clap::Error) -> anyhow::Error {
    if let Some(source) = err.source() {
        return anyhow::anyhow!("{source}");
    }
    let flag = invalid_flag(err).unwrap_or_default();
    // clap reports a flag given without its value as an empty invalid value.
    let missing = err
        .get(ContextKind::InvalidValue)
        .is_some_and(|value| value.to_string().is_empty());
    if missing {
        anyhow::anyhow!("missing value for {flag}")
    } else {
        anyhow::anyhow!("invalid value for {flag}")
    }
}

fn parse_encoding(value: Option<&str>) -> anyhow::Result<Option<Encoding>> {
    value
        .map(|value| match value {
            "json" => Ok(Encoding::Json),
            "bser" => Ok(Encoding::BserV1),
            "bser-v2" => Ok(Encoding::BserV2),
            _ => Err(anyhow::anyhow!(
                "Invalid encoding '{value}', use one of json, bser or bser-v2"
            )),
        })
        .transpose()
}

fn parse_startup_log_level(value: &str) -> Result<LogLevel, String> {
    value
        .parse::<u8>()
        .ok()
        .and_then(LogLevel::from_startup_value)
        .ok_or_else(|| "invalid value for --log-level; use one of 0, 1 or 2".to_string())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    #[cfg(unix)]
    use test_support::{EnvVarGuard, env_lock};

    fn invocation<const N: usize>(argv: [&str; N]) -> Invocation {
        parse_invocation(argv).unwrap_or_else(|err| panic!("{argv:?} should parse: {err:?}"))
    }

    fn daemon_args<const N: usize>(argv: [&str; N]) -> DaemonOptions {
        let Invocation::Daemon(args) = invocation(argv) else {
            panic!("expected daemon invocation for {argv:?}");
        };
        args
    }

    fn request<const N: usize>(argv: [&str; N]) -> RequestCommand {
        let Invocation::Request(request) = invocation(argv) else {
            panic!("expected request invocation for {argv:?}");
        };
        request
    }

    /// The message of a usage error, which exits with status 64.
    fn usage_error<const N: usize>(argv: [&str; N]) -> String {
        match parse_invocation(argv) {
            Err(ParseError::Usage(err)) => err.to_string(),
            other => panic!("expected a usage error for {argv:?}, got {other:?}"),
        }
    }

    fn clap_error<const N: usize>(argv: [&str; N]) -> clap::Error {
        match parse_invocation(argv) {
            Err(ParseError::Clap(err)) => err,
            other => panic!("expected a clap error for {argv:?}, got {other:?}"),
        }
    }

    #[test]
    fn foreground_argv_reproduces_args_through_the_cli_parser() {
        let args = DaemonOptions {
            foreground: false,
            inetd: false,
            no_site_spawner: true,
            #[cfg(unix)]
            listener: "/run/wm.sock".into(),
            #[cfg(windows)]
            listener: r"\\.\pipe\wm".into(),
            logfile: Some("/var/wm.log".into()),
            log_level: Some(LogLevel::Debug),
            verbose: true,
            statefile: Some("/var/wm.state".into()),
            no_save_state: true,
            pidfile: Some("/run/wm.pid".into()),
        };

        let argv = std::iter::once(OsString::from("watchman"))
            .chain(args.foreground_argv())
            .collect::<Vec<_>>();
        let Ok(Invocation::Daemon(parsed)) = parse_invocation(argv) else {
            panic!("daemon argv must parse as a daemon invocation");
        };

        assert!(parsed.foreground);
        assert!(parsed.no_site_spawner && parsed.verbose && parsed.no_save_state);
        assert_eq!(parsed.logfile, args.logfile);
        assert_eq!(parsed.log_level, args.log_level);
        assert_eq!(parsed.statefile, args.statefile);
        assert_eq!(parsed.pidfile, args.pidfile);
        assert_eq!(parsed.listener, args.listener);
    }

    #[test]
    fn a_request_starts_the_daemon_it_spawns_with_the_flags_it_was_given() {
        let request = request([
            "watchman",
            "-S",
            "-n",
            "--logfile=/tmp/wm.log",
            "--log-level=2",
            "--statefile=/tmp/wm.state",
            "--pidfile=/tmp/wm.pid",
            "--verbose",
            "get-sockname",
        ]);

        let args = request.daemon.spawn_args(PathBuf::from("/tmp/wm.sock"));

        assert!(!args.foreground && !args.inetd);
        assert!(args.no_site_spawner && args.no_save_state && args.verbose);
        assert_eq!(args.logfile, Some(PathBuf::from("/tmp/wm.log")));
        assert_eq!(args.log_level, Some(LogLevel::Debug));
        assert_eq!(args.statefile, Some(PathBuf::from("/tmp/wm.state")));
        assert_eq!(args.pidfile, Some(PathBuf::from("/tmp/wm.pid")));
        assert_eq!(args.listener, PathBuf::from("/tmp/wm.sock"));
    }

    #[test]
    fn cli_parses_daemon_flags_and_upstream_aliases() {
        let args = daemon_args([
            "watchman",
            "--foreground",
            "--no-spawn",
            "--unix-listener-path",
            "/tmp/watchman.sock",
            "--logfile=/tmp/watchman.log",
            "--log-level=2",
            "--statefile",
            "/tmp/watchman.state",
            "--pidfile=/tmp/watchman.pid",
            "--verbose",
            "--no-save-state",
            "--inetd",
            "-S",
        ]);
        assert!(args.foreground && args.inetd && args.no_site_spawner);
        assert!(args.verbose && args.no_save_state);
        #[cfg(unix)]
        assert_eq!(args.listener, PathBuf::from("/tmp/watchman.sock"));
        assert_eq!(args.logfile, Some(PathBuf::from("/tmp/watchman.log")));
        assert_eq!(args.log_level, Some(LogLevel::Debug));
        assert_eq!(args.statefile, Some(PathBuf::from("/tmp/watchman.state")));
        assert_eq!(args.pidfile, Some(PathBuf::from("/tmp/watchman.pid")));

        let short = daemon_args([
            "watchman",
            "-f",
            "-u",
            "/tmp/watchman.sock",
            "-o",
            "/tmp/watchman.log",
            "-n",
        ]);
        assert!(short.foreground && short.no_save_state);
        #[cfg(unix)]
        assert_eq!(short.listener, PathBuf::from("/tmp/watchman.sock"));
        assert_eq!(short.logfile, Some(PathBuf::from("/tmp/watchman.log")));

        #[cfg(unix)]
        {
            let sockname = daemon_args(["watchman", "-f", "--sockname", "/tmp/watchman.sock"]);
            assert_eq!(sockname.listener, PathBuf::from("/tmp/watchman.sock"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn cli_preserves_non_utf8_daemon_paths() {
        use std::os::unix::ffi::OsStringExt;

        let socket = OsString::from_vec(b"/tmp/watchman-\xff.sock".to_vec());
        let argv = [
            OsString::from("watchman"),
            OsString::from("--foreground"),
            OsString::from("--sockname"),
            socket.clone(),
        ];

        let Ok(Invocation::Daemon(args)) = parse_invocation(argv) else {
            panic!("expected daemon invocation");
        };

        assert_eq!(args.listener.as_os_str(), socket);
    }

    #[test]
    fn subcommands_parse_with_their_own_flags() {
        for argv in [
            vec!["watchman", "audit", "/tmp/repo"],
            vec!["watchman", "diag"],
            vec!["watchman", "rage"],
            vec![
                "watchman",
                "diag",
                "--socket",
                "/tmp/watchman.sock",
                "--watchman-cli-path",
                "/tmp/watchman-cli",
            ],
        ] {
            assert!(
                matches!(parse_invocation(argv.clone()), Ok(Invocation::Command(_))),
                "{argv:?}"
            );
        }
    }

    #[test]
    fn every_subcommand_rejects_request_options_instead_of_becoming_a_request() {
        let names = Cli::command()
            .get_subcommands()
            .map(|subcommand| subcommand.get_name().to_string())
            .collect::<Vec<_>>();
        assert!(names.iter().any(|name| name == "diag"), "{names:?}");

        for name in names {
            let err = clap_error(["watchman", &name, "--pretty"]);
            assert_eq!(err.kind(), ErrorKind::UnknownArgument, "{name}");
        }
    }

    #[test]
    fn subcommands_do_not_accept_daemon_flags() {
        assert!(matches!(
            parse_invocation(["watchman", "audit", "/tmp/repo", "--foreground"]),
            Err(ParseError::Clap(_))
        ));
        for argv in [
            ["watchman", "--foreground", "audit", "/tmp/repo"],
            ["watchman", "--no-spawn", "audit", "/tmp/repo"],
        ] {
            assert_eq!(
                usage_error(argv),
                "daemon flags cannot be combined with subcommands"
            );
        }
    }

    #[test]
    fn help_is_a_request_and_a_subcommand_after_an_option_is_not() {
        assert_eq!(request(["watchman", "help"]).words, ["help"]);
        assert_eq!(
            request(["watchman", "help", "since"]).words,
            ["help", "since"]
        );
        assert_eq!(request(["watchman", "--pretty", "diag"]).words, ["diag"]);
        assert_eq!(request(["watchman", "--", "diag"]).words, ["diag"]);
        for argv in [
            ["watchman", "--pretty", "audit"],
            ["watchman", "-p", "rage"],
            ["watchman", "--", "audit"],
        ] {
            assert_eq!(
                clap_error(argv).kind(),
                ErrorKind::InvalidSubcommand,
                "{argv:?}"
            );
        }
    }

    #[test]
    fn cli_without_command_becomes_null_request() {
        let request = request(["watchman", "--sockname", "/tmp/watchman.sock"]);

        assert_eq!(request.words, [] as [String; 0]);
        assert_eq!(request.sockname, Some(PathBuf::from("/tmp/watchman.sock")));
    }

    #[test]
    fn version_flags_print_the_version_wherever_they_are_options() {
        for argv in [
            ["watchman", "--version"],
            ["watchman", "-v"],
            ["watchman", "get-sockname"],
        ] {
            let kind = parse_invocation(argv).err().map(|err| match err {
                ParseError::Clap(err) => err.kind(),
                ParseError::Usage(_) => ErrorKind::Io,
            });
            let expected = (argv[1] != "get-sockname").then_some(ErrorKind::DisplayVersion);
            assert_eq!(kind, expected, "{argv:?}");
        }
        assert_eq!(
            clap_error(["watchman", "get-sockname", "-v"]).kind(),
            ErrorKind::DisplayVersion
        );
    }

    #[test]
    fn a_version_flag_after_the_separator_is_request_data() {
        let request = request(["watchman", "trigger", "/r", "t", "--", "echo", "-v"]);

        assert_eq!(request.words, ["trigger", "/r", "t", "--", "echo", "-v"]);
    }

    #[test]
    fn request_mode_defaults_and_encoding_flags() {
        let request = request(["watchman", "--output-encoding", "bser-v2", "get-sockname"]);

        assert_eq!(request.words, ["get-sockname"]);
        assert_eq!(request.server_encoding, None);
        assert_eq!(request.output_encoding, Some(Encoding::BserV2));
        assert!(!request.pretty && !request.persistent && !request.daemon.no_spawn);
        assert!(!request.no_local);

        let request = self::request([
            "watchman",
            "--server-encoding=json",
            "--output-encoding",
            "bser",
            "get-sockname",
        ]);
        assert_eq!(request.server_encoding, Some(Encoding::Json));
        assert_eq!(request.output_encoding, Some(Encoding::BserV1));
    }

    #[test]
    fn bser_v1_is_not_an_encoding_name() {
        assert_eq!(
            usage_error(["watchman", "--output-encoding", "bser-v1", "get-sockname"]),
            "Invalid encoding 'bser-v1', use one of json, bser or bser-v2"
        );
    }

    #[test]
    fn pretty_output_must_be_json() {
        assert!(
            usage_error([
                "watchman",
                "--pretty",
                "--output-encoding=bser",
                "get-sockname",
            ])
            .contains("--pretty cannot be combined")
        );
    }

    #[test]
    fn request_flags_apply() {
        let request = request([
            "watchman",
            "--no-spawn",
            "--no-local",
            "-p",
            "--pretty",
            "get-sockname",
        ]);
        assert!(
            request.daemon.no_spawn && request.no_local && request.persistent && request.pretty
        );

        let request = self::request(["watchman", "--pretty", "--no-pretty", "get-sockname"]);
        assert!(!request.pretty, "the later of --pretty/--no-pretty wins");
    }

    #[test]
    fn request_options_may_follow_the_command() {
        let request = request(["watchman", "since", "/tmp/root", "c:1:2", "--no-spawn"]);

        assert_eq!(request.words, ["since", "/tmp/root", "c:1:2"]);
        assert!(request.daemon.no_spawn);
    }

    #[test]
    fn request_accepts_spawn_affecting_daemon_flags() {
        let request = request([
            "watchman",
            "-S",
            "-n",
            "--sockname",
            "/tmp/watchman.sock",
            "--named-pipe-path",
            "\\\\.\\pipe\\watchman",
            "-o",
            "/tmp/watchman.log",
            "--log-level=2",
            "--statefile",
            "/tmp/watchman.state",
            "--pidfile",
            "/tmp/watchman.pid",
            "get-sockname",
        ]);

        assert_eq!(request.words, ["get-sockname"]);
        assert_eq!(request.sockname, Some(PathBuf::from("/tmp/watchman.sock")));
        assert_eq!(
            request.daemon.named_pipe_path,
            Some(PathBuf::from("\\\\.\\pipe\\watchman"))
        );
    }

    #[test]
    fn json_command_reads_the_request_from_stdin() {
        let request = request(["watchman", "-j", "--sockname", "/tmp/watchman.sock"]);

        assert!(request.json_stdin);
        assert_eq!(request.words, [] as [String; 0]);
        assert_eq!(request.sockname, Some(PathBuf::from("/tmp/watchman.sock")));

        assert!(
            usage_error(["watchman", "-j", "get-sockname"])
                .contains("--json-command cannot be combined")
        );
    }

    #[test]
    fn the_separator_ends_option_parsing() {
        let request = request(["watchman", "--no-spawn", "get-sockname", "--", "--pretty"]);

        assert!(request.daemon.no_spawn);
        assert_eq!(request.words, ["get-sockname", "--pretty"]);
        assert!(!request.pretty);
    }

    #[test]
    fn a_legacy_trigger_keeps_its_separator() {
        let request = request([
            "watchman",
            "trigger",
            "/tmp/root",
            "legacy",
            "*.rs",
            "--",
            "echo",
            "ok",
        ]);

        assert_eq!(
            request.words,
            ["trigger", "/tmp/root", "legacy", "*.rs", "--", "echo", "ok"]
        );
    }

    #[test]
    fn unknown_flags_and_daemon_client_mixes_are_rejected() {
        assert!(clap_error(["watchman", "--bogus", "get-sockname"]).use_stderr());
        assert!(
            usage_error(["watchman", "-f", "--pretty"])
                .contains("daemon flags cannot be combined with client options")
        );
        assert!(
            usage_error(["watchman", "-f", "get-sockname"])
                .contains("daemon flags cannot be combined with command requests")
        );
    }

    #[test]
    fn flag_value_errors_name_the_flag() {
        for flag in [
            "--server-encoding",
            "--output-encoding",
            "--sockname",
            "--logfile",
            "--statefile",
        ] {
            assert_eq!(
                usage_error(["watchman", "--no-spawn", flag]),
                format!("missing value for {flag}")
            );
        }
        assert_eq!(
            usage_error(["watchman", "--no-spawn", "-U"]),
            "missing value for --sockname"
        );
    }

    #[test]
    fn startup_log_level_must_be_zero_to_two() {
        assert_eq!(
            usage_error(["watchman", "--no-spawn", "--log-level", "9"]),
            "invalid value for --log-level; use one of 0, 1 or 2"
        );
        assert_eq!(
            usage_error(["watchman", "--foreground", "--log-level=3"]),
            "invalid value for --log-level; use one of 0, 1 or 2"
        );
    }

    #[test]
    fn a_subcommand_reports_its_own_value_errors() {
        let err = clap_error(["watchman", "audit", "/tmp/repo", "--sync_timeout", "soon"]);

        assert_eq!(err.kind(), ErrorKind::ValueValidation);
    }

    #[cfg(unix)]
    #[test]
    fn listener_aliases_must_agree() {
        for argv in [
            ["watchman", "-f", "-U", "/tmp/a.sock", "-u", "/tmp/b.sock"],
            ["watchman", "--no-spawn", "-U", "/a", "-u", "/b"],
        ] {
            assert!(
                usage_error(argv).contains("must point to the same path"),
                "{argv:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn foreground_without_socket_uses_the_runtime_dir_default() {
        let _guard = env_lock();
        let _runtime_dir = EnvVarGuard::set("XDG_RUNTIME_DIR", "/run/user/watchman-args-test");

        let args = daemon_args(["watchman", "--foreground"]);

        let euid = nix::unistd::geteuid();
        assert_eq!(
            args.listener,
            PathBuf::from(format!(
                "/run/user/watchman-args-test/watchman/watchman-{euid}.sock"
            ))
        );
    }

    #[cfg(windows)]
    #[test]
    fn foreground_without_named_pipe_selects_the_upstream_default_on_windows() {
        let args = daemon_args(["watchman", "--foreground"]);

        assert_eq!(
            args.listener,
            crate::daemon::default_named_pipe_path()
                .expect("Windows user name should be available")
        );
    }

    #[cfg(windows)]
    #[test]
    fn explicit_named_pipe_path_is_preserved_on_windows() {
        let args = daemon_args([
            "watchman",
            "--foreground",
            r"--named-pipe-path=\\.\pipe\watchman-explicit-test",
        ]);

        assert_eq!(
            args.listener,
            PathBuf::from(r"\\.\pipe\watchman-explicit-test")
        );
    }
}
