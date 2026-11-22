/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::error::Error as _;
use std::ffi::OsString;
use std::path::PathBuf;

#[cfg(windows)]
use anyhow::Context;
use clap::error::{ContextKind, ErrorKind};
use clap::{ArgAction, Args as ClapArgs, Parser, Subcommand, ValueEnum};

use crate::audit::AuditCmd;
use crate::diag::DiagCmd;
use crate::logging::LogLevel;
use crate::rage::RageCmd;

// The flags `spawn_background` forwards to the re-exec'd daemon. They must
// name flags of `DaemonArgs`.
pub const FOREGROUND: &str = "--foreground";
pub const NO_SITE_SPAWNER: &str = "--no-site-spawner";
pub const UNIX_LISTENER_PATH: &str = "--unix-listener-path";
pub const NAMED_PIPE_PATH: &str = "--named-pipe-path";
pub const LOGFILE: &str = "--logfile";
pub const STARTUP_LOG_LEVEL: &str = "--log-level";
pub const VERBOSE: &str = "--verbose";
pub const STATEFILE: &str = "--statefile";
pub const PIDFILE: &str = "--pidfile";
pub const NO_SAVE_STATE: &str = "--no-save-state";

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
    Daemon(Args),
    Command(Command),
    Request(RequestCommand),
}

/// Wire encoding named by `--server-encoding` and `--output-encoding`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum RequestEncoding {
    Json,
    Bser,
    BserV2,
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is an independent command-line switch"
)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RequestCommand {
    pub command: String,
    pub args: Vec<String>,
    pub json_stdin: bool,
    pub sockname: Option<PathBuf>,
    pub named_pipe_path: Option<PathBuf>,
    pub logfile: Option<PathBuf>,
    pub log_level: Option<LogLevel>,
    pub verbose: bool,
    pub statefile: Option<PathBuf>,
    pub no_save_state: bool,
    pub pidfile: Option<PathBuf>,
    pub no_site_spawner: bool,
    pub server_encoding: RequestEncoding,
    pub server_encoding_explicit: bool,
    pub output_encoding: RequestEncoding,
    pub output_encoding_explicit: bool,
    pub pretty: bool,
    pub persistent: bool,
    pub no_spawn: bool,
    pub no_local: bool,
}

/// Daemon flags and the audit/diag/rage subcommands. Client requests
/// (`watchman [OPTIONS] COMMAND [ARGS...]`) are parsed by
/// [`parse_compat_invocation`], which callers try when this grammar rejects
/// the argv.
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
    command: Option<Command>,

    #[command(flatten)]
    daemon: DaemonArgs,
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is an independent command-line switch"
)]
#[derive(Clone, Debug, Default, PartialEq, ClapArgs)]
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

#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is an independent command-line switch"
)]
/// Client-only flags. The encodings stay as text so an invalid value is
/// reported as a request error (exit status 64) rather than a clap usage error.
#[derive(Clone, Debug, Default, PartialEq, ClapArgs)]
struct ClientArgs {
    #[arg(short = 'j', long = "json-command")]
    json_command: bool,

    #[arg(short = 'p', long = "persistent")]
    persistent: bool,

    #[arg(long = "pretty", overrides_with = "no_pretty")]
    pretty: bool,

    #[arg(long = "no-pretty", overrides_with = "pretty")]
    no_pretty: bool,

    #[arg(long = "no-local")]
    no_local: bool,

    #[arg(long = "server-encoding")]
    server_encoding: Option<String>,

    #[arg(long = "output-encoding")]
    output_encoding: Option<String>,
}

/// A client request. Options may appear before or after the command name.
#[derive(Parser, Debug)]
#[command(args_override_self = true)]
struct RequestCli {
    #[command(flatten)]
    daemon: DaemonArgs,

    #[command(flatten)]
    client: ClientArgs,

    #[arg(action = ArgAction::Append)]
    request: Vec<OsString>,
}

impl Cli {
    pub fn into_invocation(self) -> anyhow::Result<Invocation> {
        match self.command {
            Some(command) => {
                if self.daemon.has_any() {
                    anyhow::bail!("daemon flags cannot be combined with subcommands");
                }
                Ok(Invocation::Command(command))
            }
            None if self.daemon.foreground || self.daemon.inetd => {
                Ok(Invocation::Daemon(self.daemon.try_into()?))
            }
            None => self
                .daemon
                .into_request(&ClientArgs::default(), String::new(), Vec::new())
                .map(Invocation::Request),
        }
    }
}

impl DaemonArgs {
    fn has_any(&self) -> bool {
        *self != Self::default()
    }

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

    fn into_request(
        self,
        client: &ClientArgs,
        command: String,
        args: Vec<String>,
    ) -> anyhow::Result<RequestCommand> {
        let server_encoding = parse_encoding(client.server_encoding.as_deref())?;
        let output_encoding = parse_encoding(client.output_encoding.as_deref())?;
        if client.pretty
            && output_encoding.is_some_and(|encoding| encoding != RequestEncoding::Json)
        {
            anyhow::bail!("--pretty cannot be combined with non-JSON output encoding");
        }

        Ok(RequestCommand {
            command,
            args,
            json_stdin: client.json_command,
            sockname: self.listener_path()?,
            named_pipe_path: select_named_pipe_path(self.named_pipe_path)?,
            logfile: self.logfile,
            log_level: self.log_level,
            verbose: self.verbose,
            statefile: self.statefile,
            no_save_state: self.no_save_state,
            pidfile: self.pidfile,
            no_site_spawner: self.no_site_spawner,
            server_encoding: server_encoding.unwrap_or(RequestEncoding::Bser),
            server_encoding_explicit: server_encoding.is_some(),
            output_encoding: output_encoding.unwrap_or(RequestEncoding::Json),
            output_encoding_explicit: output_encoding.is_some(),
            pretty: client.pretty,
            persistent: client.persistent,
            no_spawn: self.no_spawn,
            no_local: client.no_local,
        })
    }
}

impl TryFrom<DaemonArgs> for Args {
    type Error = anyhow::Error;

    fn try_from(args: DaemonArgs) -> Result<Self, Self::Error> {
        let unix_listener_path = args.listener_path()?.unwrap_or_else(default_socket_path);

        Ok(Self {
            foreground: args.foreground,
            inetd: args.inetd,
            no_site_spawner: args.no_site_spawner,
            unix_listener_path,
            named_pipe_path: select_named_pipe_path(args.named_pipe_path)?,
            logfile: args.logfile,
            log_level: args.log_level,
            verbose: args.verbose,
            statefile: args.statefile,
            no_save_state: args.no_save_state,
            pidfile: args.pidfile,
        })
    }
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is an independent command-line switch"
)]
#[derive(Clone, Debug)]
pub struct Args {
    pub foreground: bool,
    pub inetd: bool,
    pub no_site_spawner: bool,
    pub unix_listener_path: PathBuf,
    pub named_pipe_path: Option<PathBuf>,
    pub logfile: Option<PathBuf>,
    pub log_level: Option<LogLevel>,
    pub verbose: bool,
    pub statefile: Option<PathBuf>,
    pub no_save_state: bool,
    pub pidfile: Option<PathBuf>,
}

/// Parses `watchman [OPTIONS] COMMAND [ARGS...]`. Returns `None` when the argv
/// is not a client request, so the caller can report the [`Cli`] error.
pub fn parse_compat_invocation<I, T>(iter: I) -> Option<anyhow::Result<Invocation>>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString>,
{
    let mut argv = iter.into_iter().map(Into::into).collect::<Vec<_>>();
    if argv.len() <= 1 {
        return None;
    }

    // `--` ends option parsing; what follows is request data, never flags.
    let after_separator = argv
        .iter()
        .skip(1)
        .position(|arg| arg == "--")
        .map(|index| argv.split_off(index + 1));
    let RequestCli {
        daemon,
        client,
        request,
    } = match RequestCli::try_parse_from(argv) {
        Ok(cli) => cli,
        Err(err) if is_flag_value_error(&err) => return Some(Err(flag_value_error(&err))),
        Err(_) => return None,
    };

    let mut positionals = request
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    if let Some(after_separator) = after_separator {
        // A legacy `trigger` request sends `--` to the daemon as one of its own
        // arguments; any other request uses it only to end option parsing.
        if positionals
            .first()
            .is_some_and(|command| command == "trigger")
        {
            positionals.push("--".to_string());
        }
        positionals.extend(
            after_separator
                .iter()
                .skip(1)
                .map(|arg| arg.to_string_lossy().into_owned()),
        );
    }

    if daemon.foreground || daemon.inetd {
        if !positionals.is_empty() {
            return Some(Err(anyhow::anyhow!(
                "daemon flags cannot be combined with command requests"
            )));
        }
        if client != ClientArgs::default() {
            return None;
        }
        return Some(Args::try_from(daemon).map(Invocation::Daemon));
    }

    // These are subcommands of `Cli`; reaching here means their own flags were
    // invalid, which `Cli` reports.
    if matches!(
        positionals.first().map(String::as_str),
        Some("audit" | "rage")
    ) {
        return None;
    }
    if client.json_command && !positionals.is_empty() {
        return Some(Err(anyhow::anyhow!(
            "--json-command cannot be combined with positional request arguments"
        )));
    }

    let mut positionals = positionals.into_iter();
    let command = positionals.next().unwrap_or_default();
    Some(
        daemon
            .into_request(&client, command, positionals.collect())
            .map(Invocation::Request),
    )
}

/// Errors in a flag's value are request errors (exit status 64). Anything else
/// is not a request, so the [`Cli`] error describes it better.
fn is_flag_value_error(err: &clap::Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::InvalidValue | ErrorKind::ValueValidation | ErrorKind::NoEquals
    )
}

fn flag_value_error(err: &clap::Error) -> anyhow::Error {
    if let Some(source) = err.source() {
        return anyhow::anyhow!("{source}");
    }
    let flag = err
        .get(ContextKind::InvalidArg)
        .and_then(|arg| arg.to_string().split_whitespace().next().map(str::to_owned))
        .unwrap_or_default();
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

fn parse_encoding(value: Option<&str>) -> anyhow::Result<Option<RequestEncoding>> {
    value
        .map(|value| {
            RequestEncoding::from_str(value, false).map_err(|_| {
                anyhow::anyhow!("Invalid encoding '{value}', use one of json, bser or bser-v2")
            })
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

fn default_socket_path() -> PathBuf {
    #[cfg(unix)]
    {
        crate::daemon::default_socket_path()
    }
    #[cfg(not(unix))]
    {
        PathBuf::new()
    }
}

#[cfg_attr(
    not(windows),
    expect(
        clippy::unnecessary_wraps,
        reason = "only the Windows default pipe lookup can fail"
    )
)]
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
    let mut length = DWORD::try_from(username.len()).unwrap_or(DWORD::MAX);
    // SAFETY: `username` is writable for `length` UTF-16 code units, and
    // `length` points to valid initialized storage as required by GetUserNameW.
    let success = unsafe { GetUserNameW(username.as_mut_ptr(), &raw mut length) };
    if success == 0 || length == 0 {
        return Err(std::io::Error::last_os_error()).context("getting the Windows user name");
    }

    let username = String::from_utf16(&username[..length as usize - 1])
        .context("decoding the Windows user name")?;
    Ok(PathBuf::from(format!(r"\\.\pipe\watchman-{username}")))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use clap::CommandFactory;

    use super::*;
    #[cfg(unix)]
    use crate::test_support::{EnvVarGuard, env_lock};

    fn daemon_args<const N: usize>(argv: [&str; N]) -> Args {
        let cli = Cli::try_parse_from(argv).expect("daemon flags should parse");
        let Invocation::Daemon(args) = cli
            .into_invocation()
            .expect("daemon invocation should work")
        else {
            panic!("expected daemon invocation");
        };
        args
    }

    fn compat_request<const N: usize>(argv: [&str; N]) -> RequestCommand {
        let Some(Ok(Invocation::Request(request))) = parse_compat_invocation(argv) else {
            panic!("expected request invocation for {argv:?}");
        };
        request
    }

    #[test]
    fn spawn_flag_constants_name_daemon_flags() {
        let command = Cli::command();
        for flag in [
            FOREGROUND,
            NO_SITE_SPAWNER,
            UNIX_LISTENER_PATH,
            NAMED_PIPE_PATH,
            LOGFILE,
            STARTUP_LOG_LEVEL,
            VERBOSE,
            STATEFILE,
            PIDFILE,
            NO_SAVE_STATE,
        ] {
            assert!(
                command
                    .get_arguments()
                    .any(|arg| arg.get_long() == flag.strip_prefix("--")),
                "{flag} is not a daemon flag"
            );
        }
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
        assert_eq!(args.unix_listener_path, PathBuf::from("/tmp/watchman.sock"));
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
        assert_eq!(
            short.unix_listener_path,
            PathBuf::from("/tmp/watchman.sock")
        );
        assert_eq!(short.logfile, Some(PathBuf::from("/tmp/watchman.log")));

        let sockname = daemon_args(["watchman", "-f", "--sockname", "/tmp/watchman.sock"]);
        assert_eq!(
            sockname.unix_listener_path,
            PathBuf::from("/tmp/watchman.sock")
        );
    }

    #[test]
    fn cli_rejects_out_of_range_log_level() {
        let err = Cli::try_parse_from(["watchman", "--foreground", "--log-level=3"])
            .expect_err("log level 3 is not a startup level");
        assert!(
            err.to_string()
                .contains("invalid value for --log-level; use one of 0, 1 or 2")
        );
    }

    #[test]
    fn cli_rejects_conflicting_socket_aliases() {
        let cli = Cli::try_parse_from(["watchman", "-f", "-U", "/tmp/a.sock", "-u", "/tmp/b.sock"])
            .expect("flags parse");
        let err = cli.into_invocation().expect_err("aliases disagree");
        assert!(err.to_string().contains("must point to the same path"));
    }

    #[cfg(unix)]
    #[test]
    fn cli_preserves_non_utf8_daemon_paths() {
        use std::os::unix::ffi::OsStringExt;

        let socket = OsString::from_vec(b"/tmp/watchman-\xff.sock".to_vec());
        let cli = Cli::try_parse_from([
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
    fn cli_without_command_becomes_null_request() {
        let cli = Cli::try_parse_from(["watchman", "--sockname", "/tmp/watchman.sock"])
            .expect("sockname-only cli should parse");
        let Invocation::Request(request) = cli
            .into_invocation()
            .expect("sockname-only cli should become a null request")
        else {
            panic!("expected request invocation");
        };

        assert_eq!(request.command, "");
        assert_eq!(request.args, [] as [std::string::String; 0]);
        assert_eq!(request.sockname, Some(PathBuf::from("/tmp/watchman.sock")));
    }

    #[test]
    fn cli_parses_subcommands() {
        let cli = Cli::try_parse_from(["watchman", "audit", "/tmp/repo"]).unwrap();
        assert!(matches!(
            cli.into_invocation().unwrap(),
            Invocation::Command(Command::Audit(_))
        ));

        let cli = Cli::try_parse_from(["watchman", "diag"]).unwrap();
        assert!(matches!(
            cli.into_invocation().unwrap(),
            Invocation::Command(Command::Diag(_))
        ));

        let cli = Cli::try_parse_from([
            "watchman",
            "diag",
            "--socket",
            "/tmp/watchman.sock",
            "--watchman-cli-path",
            "/tmp/watchman-cli",
        ])
        .unwrap();
        let Invocation::Command(Command::Diag(cmd)) = cli.into_invocation().unwrap() else {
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
    fn cli_rejects_mixing_subcommands_and_daemon_flags() {
        let err = Cli::try_parse_from(["watchman", "audit", "/tmp/repo", "--foreground"])
            .expect_err("subcommands should not accept daemon flags");

        assert!(
            err.to_string().contains("--foreground")
                || err
                    .to_string()
                    .contains("daemon flags cannot be combined with subcommands")
        );
    }

    #[test]
    fn compat_parser_recognizes_request_mode() {
        let request = compat_request(["watchman", "--output-encoding", "bser-v2", "get-sockname"]);

        assert_eq!(request.command, "get-sockname");
        assert_eq!(request.server_encoding, RequestEncoding::Bser);
        assert!(!request.server_encoding_explicit);
        assert_eq!(request.output_encoding, RequestEncoding::BserV2);
        assert!(request.output_encoding_explicit);
        assert!(!request.pretty && !request.persistent && !request.no_spawn && !request.no_local);
    }

    #[test]
    fn compat_parser_accepts_encoding_flags_in_both_spellings() {
        let request = compat_request([
            "watchman",
            "--server-encoding=json",
            "--output-encoding",
            "bser",
            "get-sockname",
        ]);

        assert_eq!(request.server_encoding, RequestEncoding::Json);
        assert!(request.server_encoding_explicit);
        assert_eq!(request.output_encoding, RequestEncoding::Bser);
        assert!(request.output_encoding_explicit);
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
    fn compat_parser_rejects_pretty_with_binary_output() {
        let Some(Err(err)) = parse_compat_invocation([
            "watchman",
            "--pretty",
            "--output-encoding=bser",
            "get-sockname",
        ]) else {
            panic!("expected request parse error");
        };
        assert!(err.to_string().contains("--pretty cannot be combined"));
    }

    #[test]
    fn compat_parser_applies_request_flags() {
        let request = compat_request([
            "watchman",
            "--no-spawn",
            "--no-local",
            "-p",
            "--pretty",
            "get-sockname",
        ]);
        assert!(request.no_spawn && request.no_local && request.persistent && request.pretty);

        let request = compat_request(["watchman", "--pretty", "--no-pretty", "get-sockname"]);
        assert!(!request.pretty, "the later of --pretty/--no-pretty wins");
    }

    #[test]
    fn compat_parser_accepts_options_after_the_command() {
        let request = compat_request(["watchman", "since", "/tmp/root", "c:1:2", "--no-spawn"]);

        assert_eq!(request.command, "since");
        assert_eq!(request.args, ["/tmp/root", "c:1:2"]);
        assert!(request.no_spawn);
    }

    #[test]
    fn compat_parser_accepts_spawn_affecting_daemon_flags_for_requests() {
        let request = compat_request([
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

        assert_eq!(request.command, "get-sockname");
        assert!(request.no_site_spawner);
        assert!(request.no_save_state);
        assert_eq!(request.sockname, Some(PathBuf::from("/tmp/watchman.sock")));
        assert_eq!(
            request.named_pipe_path,
            Some(PathBuf::from("\\\\.\\pipe\\watchman"))
        );
        assert_eq!(request.logfile, Some(PathBuf::from("/tmp/watchman.log")));
        assert_eq!(request.log_level, Some(LogLevel::Debug));
        assert_eq!(
            request.statefile,
            Some(PathBuf::from("/tmp/watchman.state"))
        );
        assert_eq!(request.pidfile, Some(PathBuf::from("/tmp/watchman.pid")));
    }

    #[test]
    fn compat_parser_recognizes_json_command_mode() {
        let request = compat_request(["watchman", "-j", "--sockname", "/tmp/watchman.sock"]);

        assert!(request.json_stdin);
        assert_eq!(request.command, "");
        assert_eq!(request.args, [] as [std::string::String; 0]);
        assert_eq!(request.sockname, Some(PathBuf::from("/tmp/watchman.sock")));
    }

    #[test]
    fn compat_parser_rejects_json_command_with_positionals() {
        let Some(Err(err)) = parse_compat_invocation(["watchman", "-j", "get-sockname"]) else {
            panic!("expected request parse error");
        };
        assert!(
            err.to_string()
                .contains("--json-command cannot be combined")
        );
    }

    #[test]
    fn compat_parser_stops_parsing_options_at_end_of_options() {
        let request = compat_request(["watchman", "--no-spawn", "get-sockname", "--", "--pretty"]);

        assert!(request.no_spawn);
        assert_eq!(request.command, "get-sockname");
        assert_eq!(request.args, ["--pretty"]);
        assert!(!request.pretty);
    }

    #[test]
    fn compat_parser_preserves_legacy_trigger_separator() {
        let request = compat_request([
            "watchman",
            "trigger",
            "/tmp/root",
            "legacy",
            "*.rs",
            "--",
            "echo",
            "ok",
        ]);

        assert_eq!(request.command, "trigger");
        assert_eq!(
            request.args,
            ["/tmp/root", "legacy", "*.rs", "--", "echo", "ok"]
        );
    }

    #[test]
    fn compat_parser_defers_unknown_flags_and_subcommand_errors_to_cli() {
        assert!(parse_compat_invocation(["watchman", "--bogus", "get-sockname"]).is_none());
        assert!(parse_compat_invocation(["watchman", "audit", "--pretty"]).is_none());
        assert!(parse_compat_invocation(["watchman", "-f", "--pretty"]).is_none());
        assert!(parse_compat_invocation(["watchman"]).is_none());
    }

    #[test]
    fn compat_parser_routes_daemon_startup() {
        let Some(Ok(Invocation::Daemon(args))) = parse_compat_invocation([
            "watchman",
            "-f",
            "--sockname=/tmp/watchman.sock",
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
    fn compat_parser_rejects_daemon_flags_with_requests() {
        let Some(Err(err)) = parse_compat_invocation(["watchman", "-f", "get-sockname"]) else {
            panic!("expected request parse error");
        };
        assert!(err.to_string().contains("daemon flags cannot be combined"));
    }

    fn request_error<const N: usize>(argv: [&str; N]) -> String {
        match parse_compat_invocation(argv) {
            Some(Err(err)) => err.to_string(),
            other => panic!("expected a request error, got {other:?}"),
        }
    }

    #[test]
    fn request_flag_without_value_reports_the_flag() {
        for flag in [
            "--server-encoding",
            "--output-encoding",
            "--sockname",
            "--logfile",
            "--statefile",
        ] {
            assert_eq!(
                request_error(["watchman", "--no-spawn", flag]),
                format!("missing value for {flag}")
            );
        }
    }

    #[test]
    fn request_short_flag_without_value_reports_its_long_name() {
        assert_eq!(
            request_error(["watchman", "--no-spawn", "-U"]),
            "missing value for --sockname"
        );
    }

    #[test]
    fn request_rejects_an_out_of_range_log_level() {
        assert_eq!(
            request_error(["watchman", "--no-spawn", "--log-level", "9", "get-sockname"]),
            "invalid value for --log-level; use one of 0, 1 or 2"
        );
    }

    #[test]
    fn request_rejects_conflicting_listener_aliases() {
        let message = request_error([
            "watchman",
            "--no-spawn",
            "-U",
            "/a",
            "-u",
            "/b",
            "get-sockname",
        ]);
        assert!(message.contains("must point to the same path"), "{message}");
    }

    #[cfg(unix)]
    #[test]
    fn foreground_without_socket_uses_the_runtime_dir_default() {
        let _guard = env_lock();
        let _runtime_dir = EnvVarGuard::set("XDG_RUNTIME_DIR", "/run/user/watchman-args-test");

        let args = daemon_args(["watchman", "--foreground"]);

        let euid = nix::unistd::geteuid();
        assert_eq!(
            args.unix_listener_path,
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
            args.named_pipe_path,
            Some(default_named_pipe_path().expect("Windows user name should be available"))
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
            args.named_pipe_path,
            Some(PathBuf::from(r"\\.\pipe\watchman-explicit-test"))
        );
    }
}
