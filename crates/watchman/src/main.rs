/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use anyhow::Context;
use clap::Parser;
use serde_bser::{BSER_MAGIC, BSER_VERSION_1, BSER_VERSION_2};
use watchman::args::Args;
use watchman::args::Cli;
use watchman::args::Command;
use watchman::args::Invocation;
use watchman::args::RequestCommand;
use watchman::args::RequestEncoding;
use watchman::args::parse_compat_invocation;
use watchman::audit::AuditOutcome;
use watchman::daemon::{run_foreground, spawn_background};

#[expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "the CLI entry point reports the version and usage errors"
)]
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let argv = std::env::args_os().collect::<Vec<_>>();
    if should_print_version(&argv) {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let cli = match Cli::try_parse_from(argv.clone()) {
        Ok(cli) => cli,
        Err(err) => match parse_compat_invocation(argv) {
            Some(Ok(invocation)) => return dispatch(invocation).await,
            Some(Err(parse_err)) => {
                eprintln!("{parse_err}");
                // EX_USAGE from sysexits.h.
                std::process::exit(64);
            }
            None => err.exit(),
        },
    };

    dispatch(cli.into_invocation()?).await
}

fn should_print_version(argv: &[std::ffi::OsString]) -> bool {
    argv.iter()
        .skip(1)
        .any(|arg| matches!(arg.to_str(), Some("--version" | "-v")))
}

#[expect(
    clippy::exit,
    reason = "audit reports its outcome through the exit status"
)]
async fn dispatch(invocation: Invocation) -> anyhow::Result<()> {
    match invocation {
        Invocation::Command(Command::Audit(cmd)) => match cmd.run().await? {
            AuditOutcome::Clean => Ok(()),
            outcome => std::process::exit(outcome.exit_code()),
        },
        Invocation::Command(Command::Diag(cmd)) => cmd.run().await,
        Invocation::Command(Command::Rage(cmd)) => cmd.run(),
        Invocation::Request(request) => run_request(request).await,
        Invocation::Daemon(args) => {
            if args.foreground || args.inetd {
                run_foreground(args)
            } else {
                spawn_background(args)
            }
        }
    }
}

#[cfg(unix)]
#[expect(
    clippy::unused_async,
    reason = "the Windows variant awaits named-pipe I/O"
)]
#[expect(
    clippy::exit,
    reason = "a failed request exits with the status Watchman clients expect"
)]
async fn run_request(mut request: RequestCommand) -> anyhow::Result<()> {
    use std::io::Write;
    use std::path::PathBuf;
    use std::time::Duration;

    let (mut request_value, json_text_request) = build_request(&mut request)?;
    if let Err(response) = validate_cli_request(&mut request_value) {
        write_cli_responses(&request, vec![response])?;
        std::process::exit(1);
    }
    let is_null_request = request_value.is_empty();
    let explicit_socket = request
        .sockname
        .clone()
        .or_else(|| std::env::var_os("WATCHMAN_SOCK").map(PathBuf::from));
    let allow_spawn = !request.no_spawn;

    let mut stream = match explicit_socket {
        Some(socket) => match watchman_client::connect_unix_socket(&socket) {
            Ok(stream) => stream,
            Err(err) if allow_spawn && error_kind_allows_spawn(&err) => {
                spawn_requested_daemon(&request, socket.clone())?;
                if is_null_request {
                    return Ok(());
                }
                watchman_client::connect_unix_socket(&socket).map_err(|connect_err| {
                    anyhow::Error::new(connect_err).context(format!(
                        "spawned a background daemon for explicit socket {}, but could not connect",
                        socket.display()
                    ))
                })?
            }
            Err(_err)
                if request.no_spawn
                    && !request.no_local
                    && command_supports_client_mode(&request_value) =>
            {
                return write_local_client_mode_response(&request, &request_value, &socket);
            }
            Err(err) => return Err(err.into()),
        },
        None => match connect_existing_request_socket() {
            Ok(stream) => stream,
            Err(err) if allow_spawn => {
                spawn_requested_daemon(&request, request_socket_path(&request))?;
                if is_null_request {
                    return Ok(());
                }
                connect_existing_request_socket().map_err(|connect_err| {
                    connect_err.context(format!(
                        "spawned a background daemon after connect/discovery failed ({err}), but could not reach the published socket"
                    ))
                })?
            }
            Err(err)
                if request.no_spawn
                    && !request.no_local
                    && command_supports_client_mode(&request_value)
                    && error_allows_client_mode(&err) =>
            {
                let socket_path = request_socket_path(&request);
                return write_local_client_mode_response(&request, &request_value, &socket_path);
            }
            Err(err) => return Err(err),
        },
    };
    watchman::daemon::set_unix_stream_read_timeout(
        &stream,
        if request.persistent {
            None
        } else {
            Some(Duration::from_secs(2))
        },
    )?;

    if is_null_request {
        return Ok(());
    }

    let wait_for_unilateral =
        request_value.first().and_then(|value| value.as_str()) == Some("subscribe");
    let payload =
        encode_request_payload(&request_value, request.server_encoding, json_text_request)?;
    stream.write_all(&payload)?;
    let (responses, closed) = read_responses(
        &mut stream,
        &request,
        Framing::of(request.server_encoding),
        wait_for_unilateral,
    )?;
    write_cli_responses(&request, responses)?;
    if request.persistent && closed {
        anyhow::bail!("watchman persistent session ended after server closed the socket");
    }

    Ok(())
}

#[cfg(unix)]
fn connect_existing_request_socket() -> anyhow::Result<std::os::unix::net::UnixStream> {
    let discovery_result = watchman::daemon::read_discovery_socket_path();
    let default_socket = watchman::daemon::default_socket_path();
    let mut candidates = Vec::new();

    if let Ok(socket) = discovery_result.as_ref() {
        candidates.push(socket.clone());
    }
    if !candidates
        .iter()
        .any(|candidate| candidate == &default_socket)
        && default_socket.exists()
    {
        candidates.push(default_socket);
    }

    let mut last_error = None;
    for socket in candidates {
        match watchman_client::connect_unix_socket(&socket) {
            Ok(stream) => return Ok(stream),
            Err(err) => last_error = Some((socket, err)),
        }
    }

    if let Some((socket, err)) = last_error {
        return Err(err).with_context(|| {
            format!(
                "failed to connect to watchman socket at {}",
                socket.display()
            )
        });
    }

    match discovery_result {
        Ok(socket) => anyhow::bail!(
            "failed to connect to watchman socket at {}",
            socket.display()
        ),
        Err(err) => Err(err),
    }
}

#[cfg(any(unix, windows))]
fn background_daemon_args(
    request: &RequestCommand,
    unix_listener_path: std::path::PathBuf,
) -> Args {
    Args {
        foreground: false,
        inetd: false,
        no_site_spawner: request.no_site_spawner,
        unix_listener_path,
        named_pipe_path: request.named_pipe_path.clone(),
        logfile: request.logfile.clone(),
        log_level: request.log_level,
        verbose: request.verbose,
        statefile: request.statefile.clone(),
        no_save_state: request.no_save_state,
        pidfile: request.pidfile.clone(),
    }
}

#[cfg(unix)]
fn spawn_requested_daemon(
    request: &RequestCommand,
    socket_path: std::path::PathBuf,
) -> anyhow::Result<()> {
    spawn_background(background_daemon_args(request, socket_path))
}

#[cfg(windows)]
#[expect(
    clippy::exit,
    reason = "a failed request exits with the status Watchman clients expect"
)]
async fn run_request(mut request: RequestCommand) -> anyhow::Result<()> {
    use tokio::io::AsyncWriteExt;

    let (mut request_value, json_text_request) = build_request(&mut request)?;
    if let Err(response) = validate_cli_request(&mut request_value) {
        write_cli_responses(&request, vec![response])?;
        std::process::exit(1);
    }
    let is_null_request = request_value.is_empty();
    let pipe = match request.named_pipe_path.clone() {
        Some(pipe) => pipe,
        None => watchman::args::default_named_pipe_path()?,
    };
    // Pass the resolved default to the spawned daemon too, so it binds the
    // same pipe that this request will retry.
    request.named_pipe_path = Some(pipe.clone());
    let allow_spawn = !request.no_spawn;

    let mut stream = match watchman::named_pipe::NamedPipe::connect(pipe.clone()).await {
        Ok(stream) => stream,
        Err(err) if allow_spawn && error_allows_spawn(&err) => {
            spawn_requested_daemon(&request)?;
            if is_null_request {
                return Ok(());
            }
            connect_spawned_named_pipe(pipe.clone())
                .await
                .context(format!(
                    "spawned a background daemon for named pipe {}, but could not connect",
                    pipe.display()
                ))?
        }
        Err(err) => return Err(err.into()),
    };

    if is_null_request {
        return Ok(());
    }

    let payload =
        encode_request_payload(&request_value, request.server_encoding, json_text_request)?;
    stream.write_all(&payload).await?;
    let (responses, closed) =
        read_responses_async(&mut stream, &request, Framing::of(request.server_encoding)).await?;
    write_cli_responses(&request, responses)?;
    if request.persistent && closed {
        anyhow::bail!("watchman persistent session ended after server closed the named pipe");
    }

    Ok(())
}

#[cfg(windows)]
async fn connect_spawned_named_pipe(
    pipe: std::path::PathBuf,
) -> anyhow::Result<watchman::named_pipe::NamedPipe> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match watchman::named_pipe::NamedPipe::connect(pipe.clone()).await {
            Ok(stream) => return Ok(stream),
            Err(err) if error_allows_spawn(&err) && tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            Err(err) => return Err(err.into()),
        }
    }
}

#[cfg(windows)]
fn error_allows_spawn(err: &watchman::Error) -> bool {
    matches!(err, watchman::Error::Connect { source, .. } if error_kind_allows_spawn(source))
}

#[cfg(windows)]
fn spawn_requested_daemon(request: &RequestCommand) -> anyhow::Result<()> {
    spawn_background(background_daemon_args(
        request,
        request.sockname.clone().unwrap_or_default(),
    ))
}

#[cfg(unix)]
fn request_socket_path(request: &RequestCommand) -> std::path::PathBuf {
    request
        .sockname
        .clone()
        .unwrap_or_else(watchman::daemon::default_socket_path)
}

#[cfg(not(any(unix, windows)))]
async fn run_request(_request: RequestCommand) -> anyhow::Result<()> {
    anyhow::bail!("watchman CLI request mode currently supports Unix domain sockets only")
}

fn build_request(request: &mut RequestCommand) -> anyhow::Result<(Vec<serde_json::Value>, bool)> {
    if request.json_stdin {
        let (request_value, input_encoding) = decode_stdin_request(std::io::stdin().lock())?;
        if !request.server_encoding_explicit {
            request.server_encoding = match input_encoding {
                StdinRequestEncoding::Json => request.server_encoding,
                StdinRequestEncoding::BserV1 => RequestEncoding::Bser,
                StdinRequestEncoding::BserV2 => RequestEncoding::BserV2,
            };
        }
        if !request.output_encoding_explicit && !request.pretty {
            request.output_encoding = match input_encoding {
                StdinRequestEncoding::Json => request.output_encoding,
                StdinRequestEncoding::BserV1 => RequestEncoding::Bser,
                StdinRequestEncoding::BserV2 => RequestEncoding::BserV2,
            };
        }
        let json_text = matches!(input_encoding, StdinRequestEncoding::Json);
        return Ok((request_value, json_text));
    }

    if request.command.is_empty() && request.args.is_empty() {
        return Ok((Vec::new(), false));
    }

    let mut values = Vec::with_capacity(request.args.len() + 1);
    values.push(serde_json::Value::String(request.command.clone()));
    values.extend(
        request
            .args
            .iter()
            .map(|arg| serde_json::Value::String(arg.clone())),
    );
    Ok((values, false))
}

#[cfg(any(unix, windows))]
fn validate_cli_request(request: &mut [serde_json::Value]) -> Result<(), serde_json::Value> {
    let Some(command) = request.first().and_then(|value| value.as_str()) else {
        return Ok(());
    };
    if !uses_cli_root_validator(command) {
        return Ok(());
    }
    if request.len() < 2 {
        return Err(cli_validation_error("wrong number of arguments"));
    }

    let Some(path) = request.get(1).and_then(|value| value.as_str()) else {
        return Err(cli_validation_error(
            "second argument must be a string expressing the path to the watch",
        ));
    };

    let resolved = std::fs::canonicalize(path).map_err(|err| {
        cli_validation_error(&format!(
            "Could not resolve {path} to the canonical watch path: {err}"
        ))
    })?;
    request[1] = serde_json::Value::String(resolved.display().to_string());
    Ok(())
}

#[cfg(any(unix, windows))]
fn uses_cli_root_validator(command: &str) -> bool {
    matches!(
        command,
        "clock"
            | "debug-ageout"
            | "debug-get-subscriptions"
            | "debug-recrawl"
            | "debug-root-status"
            | "debug-set-parallel-crawl"
            | "debug-show-cursors"
            | "debug-status"
            | "debug-symlink-target-cache"
            | "debug-watcher-info"
            | "debug-watcher-info-clear"
            | "find"
            | "flush-subscriptions"
            | "get-config"
            | "query"
            | "since"
            | "state-enter"
            | "state-leave"
            | "subscribe"
            | "trigger"
            | "trigger-del"
            | "trigger-list"
            | "unsubscribe"
            | "watch"
            | "watch-del"
            | "watch-project"
    )
}

#[cfg(any(unix, windows))]
fn cli_validation_error(message: &str) -> serde_json::Value {
    serde_json::json!({
        "version": watchman::PROTOCOL_VERSION,
        "error": format!("failed to validate command: {message}"),
        "cli_validated": true,
    })
}

enum StdinRequestEncoding {
    Json,
    BserV1,
    BserV2,
}

fn decode_stdin_request(
    mut reader: impl std::io::BufRead,
) -> anyhow::Result<(Vec<serde_json::Value>, StdinRequestEncoding)> {
    if reader.fill_buf()?.first() != Some(&BSER_MAGIC) {
        let value = serde_json::Deserializer::from_reader(reader)
            .into_iter::<serde_json::Value>()
            .next()
            .transpose()
            .context("failed to parse stdin JSON request")?
            .context("--json-command expected a JSON array request on stdin")?;
        let serde_json::Value::Array(request) = value else {
            anyhow::bail!("--json-command expected a JSON array request on stdin");
        };
        return Ok((request, StdinRequestEncoding::Json));
    }

    let (request, input_encoding) = decode_bser_request(reader).context(
        "failed to parse stdin JSON or BSER request; --json-command expected a JSON array or BSER request on stdin",
    )?;
    Ok((request, input_encoding))
}

fn decode_bser_request(
    mut reader: impl std::io::Read,
) -> anyhow::Result<(Vec<serde_json::Value>, StdinRequestEncoding)> {
    let mut magic = [0; 2];
    reader.read_exact(&mut magic)?;
    let encoding = match magic {
        [BSER_MAGIC, BSER_VERSION_1] => StdinRequestEncoding::BserV1,
        [BSER_MAGIC, BSER_VERSION_2] => StdinRequestEncoding::BserV2,
        _ => anyhow::bail!("invalid BSER header: {magic:?}"),
    };
    let request: Vec<serde_bser::value::Value> =
        serde_bser::from_reader(std::io::Read::chain(magic.as_slice(), reader))?;
    let mut request = request
        .into_iter()
        .map(watchman::protocol_value::from_bser_value)
        .collect::<Vec<_>>();
    for value in &mut request {
        watchman::protocol_value::normalize_request_text(value);
    }
    Ok((request, encoding))
}

#[cfg(unix)]
fn command_supports_client_mode(request: &[serde_json::Value]) -> bool {
    match request.first().and_then(|value| value.as_str()) {
        Some("version" | "list-capabilities" | "get-sockname" | "find") => true,
        Some("query") => request
            .get(2)
            .and_then(|value| value.get("since"))
            .and_then(|since| since.as_object())
            .and_then(|since| since.get("scm"))
            .is_none(),
        _ => false,
    }
}

#[cfg(unix)]
fn error_allows_client_mode(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(error_kind_allows_spawn)
    })
}

#[cfg(any(unix, windows))]
fn error_kind_allows_spawn(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
    )
}

#[cfg(unix)]
fn write_local_client_mode_response(
    request: &RequestCommand,
    request_value: &[serde_json::Value],
    sockname: &std::path::Path,
) -> anyhow::Result<()> {
    let responses = watchman::protocol::handle_client_mode_request(
        request_value,
        &sockname.display().to_string(),
    )
    .ok_or_else(|| anyhow::anyhow!("client mode not available for this command"))?;

    write_cli_responses(request, responses)
}

#[cfg(any(unix, windows))]
fn encode_request_payload(
    request_value: &[serde_json::Value],
    server_encoding: RequestEncoding,
    json_text_request: bool,
) -> anyhow::Result<Vec<u8>> {
    match server_encoding {
        RequestEncoding::Json => {
            let mut payload = serde_json::to_vec(request_value)?;
            payload.push(b'\n');
            Ok(payload)
        }
        // A request parsed from JSON text has no byte strings: serializing it
        // without the byte-aware conversion keeps a client object that happens
        // to look like the internal tag an object.
        RequestEncoding::Bser if json_text_request => {
            Ok(serde_bser::serialize_v1(Vec::new(), request_value)?)
        }
        RequestEncoding::Bser => Ok(serde_bser::serialize_v1(
            Vec::new(),
            watchman::protocol_value::ByteAwareArray(request_value),
        )?),
        RequestEncoding::BserV2 if json_text_request => {
            Ok(serde_bser::ser::serialize(Vec::new(), request_value)?)
        }
        RequestEncoding::BserV2 => Ok(serde_bser::ser::serialize(
            Vec::new(),
            watchman::protocol_value::ByteAwareArray(request_value),
        )?),
    }
}

#[cfg(any(unix, windows))]
fn write_cli_responses(
    request: &RequestCommand,
    responses: Vec<serde_json::Value>,
) -> anyhow::Result<()> {
    use std::io::Write;

    let mut stdout = std::io::stdout().lock();
    match request.output_encoding {
        RequestEncoding::Json => {
            for mut response in responses {
                watchman::protocol_value::restore_reserved_keys(&mut response);
                restore_sockname_text_for_json(&mut response);
                let text = if request.pretty {
                    serde_json::to_string_pretty(&response)?
                } else {
                    serde_json::to_string(&response)?
                };
                writeln!(stdout, "{text}")?;
            }
        }
        RequestEncoding::Bser | RequestEncoding::BserV2 => {
            for response in responses {
                let payload = match request.output_encoding {
                    RequestEncoding::Bser => serde_bser::serialize_v1(
                        Vec::new(),
                        watchman::protocol_value::ByteAware(&response),
                    )?,
                    RequestEncoding::BserV2
                        if matches!(request.server_encoding, RequestEncoding::BserV2) =>
                    {
                        serde_bser::ser::serialize(
                            Vec::new(),
                            watchman::protocol_value::ByteAware(&response),
                        )?
                    }
                    RequestEncoding::BserV2 => serde_bser::ser::serialize(
                        Vec::new(),
                        watchman::protocol_value::ByteStringAware(&response),
                    )?,
                    RequestEncoding::Json => unreachable!("JSON handled above"),
                };
                stdout.write_all(&payload)?;
            }
        }
    }

    stdout.flush()?;
    Ok(())
}

/// JSON cannot represent BSER byte strings. Watchman's `sockname` is a byte
/// string on BSER, but its valid UTF-8 spelling remains text in JSON output.
fn restore_sockname_text_for_json(response: &mut serde_json::Value) {
    let Some(bytes) = response
        .get("sockname")
        .and_then(watchman::protocol_value::as_byte_string)
    else {
        return;
    };
    let Ok(sockname) = String::from_utf8(bytes) else {
        return;
    };
    if let Some(object) = response.as_object_mut() {
        object.insert("sockname".to_string(), serde_json::Value::String(sockname));
    }
}

#[cfg(windows)]
async fn read_responses_async(
    stream: &mut watchman::named_pipe::NamedPipe,
    request: &RequestCommand,
    framing: Framing,
) -> anyhow::Result<(Vec<serde_json::Value>, bool)> {
    use tokio::io::AsyncReadExt;

    let persistent = request.persistent;
    let mut received = false;
    let mut buffer = Vec::new();
    let mut responses = Vec::new();
    let mut chunk = [0; 4096];
    let mut closed = false;
    loop {
        let timeout = if persistent {
            None
        } else if responses.is_empty() {
            Some(std::time::Duration::from_secs(30))
        } else {
            Some(std::time::Duration::from_secs(2))
        };
        let read = match timeout {
            Some(timeout) => match tokio::time::timeout(timeout, stream.read(&mut chunk)).await {
                Ok(result) => result?,
                Err(_) if responses.is_empty() => {
                    anyhow::bail!("timed out waiting for a response from the watchman server")
                }
                Err(_) => break,
            },
            None => stream.read(&mut chunk).await?,
        };
        if read == 0 {
            closed = true;
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        responses.extend(take_complete_responses(framing, &mut buffer)?);
        if !persistent && !responses.is_empty() && buffer.is_empty() {
            break;
        }
        if persistent && !responses.is_empty() {
            write_cli_responses(request, std::mem::take(&mut responses))?;
            received = true;
        }
    }

    finish_responses(framing, &buffer, &mut responses)?;
    if !received && responses.is_empty() {
        anyhow::bail!("watchman server closed the named pipe without replying");
    }
    Ok((responses, closed))
}

/// How a server delimits responses on the wire.
#[cfg(any(unix, windows))]
#[derive(Clone, Copy)]
enum Framing {
    /// One JSON document per line.
    JsonLines,
    /// Length-prefixed BSER frames.
    Bser,
}

#[cfg(any(unix, windows))]
impl Framing {
    fn of(encoding: RequestEncoding) -> Self {
        match encoding {
            RequestEncoding::Json => Self::JsonLines,
            RequestEncoding::Bser | RequestEncoding::BserV2 => Self::Bser,
        }
    }
}

/// Removes and decodes every complete response at the front of `buffer`.
#[cfg(any(unix, windows))]
fn take_complete_responses(
    framing: Framing,
    buffer: &mut Vec<u8>,
) -> anyhow::Result<Vec<serde_json::Value>> {
    let mut responses = Vec::new();
    match framing {
        Framing::JsonLines => {
            while let Some(newline) = buffer.iter().position(|byte| *byte == b'\n') {
                let line = buffer.drain(..=newline).collect::<Vec<_>>();
                let line = &line[..line.len() - 1];
                if !line.is_empty() {
                    responses.push(serde_json::from_slice(line)?);
                }
            }
        }
        Framing::Bser => {
            while let Some(frame_len) = serde_bser::frame::parse_frame_length(buffer)? {
                if buffer.len() < frame_len {
                    break;
                }
                let frame = buffer.drain(..frame_len).collect::<Vec<_>>();
                responses.push(decode_bser_response(&frame)?);
            }
        }
    }
    Ok(responses)
}

/// Handles the bytes left in `buffer` once the stream stops: an unterminated
/// final JSON document is a response, but a partial BSER frame is an error.
#[cfg(any(unix, windows))]
fn finish_responses(
    framing: Framing,
    buffer: &[u8],
    responses: &mut Vec<serde_json::Value>,
) -> anyhow::Result<()> {
    if buffer.is_empty() {
        return Ok(());
    }
    match framing {
        Framing::JsonLines => responses.push(serde_json::from_slice(buffer)?),
        Framing::Bser => {
            anyhow::bail!("watchman server returned an incomplete BSER response frame")
        }
    }
    Ok(())
}

#[cfg(unix)]
fn has_unilateral_envelope(responses: &[serde_json::Value]) -> bool {
    responses.iter().any(|response| {
        response
            .get("unilateral")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
    })
}

#[cfg(unix)]
fn read_responses(
    stream: &mut std::os::unix::net::UnixStream,
    request: &RequestCommand,
    framing: Framing,
    wait_for_unilateral: bool,
) -> anyhow::Result<(Vec<serde_json::Value>, bool)> {
    let persistent = request.persistent;
    let mut received = false;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut buffer = Vec::new();
    let mut responses = Vec::new();
    let mut chunk = [0; 4096];
    let mut closed = false;
    loop {
        match std::io::Read::read(stream, &mut chunk) {
            Ok(0) => {
                closed = true;
                break;
            }
            Ok(read) => {
                buffer.extend_from_slice(&chunk[..read]);
                responses.extend(take_complete_responses(framing, &mut buffer)?);
                // A subscribe request produces an ack and a settle unilateral
                // that the server emits a tick later, so it may not land in
                // the same read. Keep collecting until it arrives or the
                // stream's read timeout expires.
                if !persistent
                    && !responses.is_empty()
                    && buffer.is_empty()
                    && (!wait_for_unilateral || has_unilateral_envelope(&responses))
                {
                    break;
                }
            }
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::TimedOut =>
            {
                if responses.is_empty() && std::time::Instant::now() < deadline {
                    continue;
                }
                if responses.is_empty() {
                    return Err(err.into());
                }
                break;
            }
            Err(err) => return Err(err.into()),
        }
        if persistent && !responses.is_empty() {
            write_cli_responses(request, std::mem::take(&mut responses))?;
            received = true;
        }
    }

    finish_responses(framing, &buffer, &mut responses)?;
    if !received && responses.is_empty() {
        anyhow::bail!("watchman server closed the socket without replying");
    }
    Ok((responses, closed))
}

#[cfg(any(unix, windows))]
fn decode_bser_response(frame: &[u8]) -> anyhow::Result<serde_json::Value> {
    use serde::Deserialize;

    let mut deserializer =
        serde_bser::de::Deserializer::new(serde_bser::de::SliceRead::new(frame))?;
    let value = serde_bser::value::Value::deserialize(&mut deserializer)?;
    deserializer.end()?;

    // With no Unicode-string opcode (BSER v1, or v2 with Unicode disabled) a
    // byte string is the only string type, so valid UTF-8 can be projected to
    // text for display. For a v2 frame with Unicode enabled a byte string is
    // real data and keeps its tag.
    let bytes_are_text = deserializer.version() == 1
        || deserializer.capabilities() & serde_bser::BSER_CAP_DISABLE_UNICODE != 0;
    Ok(watchman::protocol_value::from_bser_response(
        value,
        bytes_are_text,
    ))
}

#[cfg(test)]
mod tests {
    use std::io::{BufReader, Cursor, Read};

    use serde_json::json;

    use super::{StdinRequestEncoding, decode_stdin_request};

    #[cfg(any(unix, windows))]
    use super::{
        Framing, decode_bser_response, finish_responses, take_complete_responses,
        validate_cli_request,
    };

    #[test]
    fn stdin_request_finishes_without_eof() {
        struct OpenStdin;

        impl Read for OpenStdin {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("request parser waited for stdin EOF"))
            }
        }

        let request = vec![json!("version")];
        let cases = [
            (br#"["version"]"#.to_vec(), 0),
            (b"[\n  \"version\"\n]\n".to_vec(), 0),
            (
                serde_bser::ser::serialize_v1(Vec::new(), &request).unwrap(),
                1,
            ),
            (serde_bser::ser::serialize(Vec::new(), &request).unwrap(), 2),
        ];
        for (input, version) in cases {
            let reader = BufReader::with_capacity(1, Cursor::new(input).chain(OpenStdin));
            let (decoded, encoding) = decode_stdin_request(reader).unwrap();
            assert_eq!(decoded, request);
            assert!(matches!(
                (version, encoding),
                (0, StdinRequestEncoding::Json)
                    | (1, StdinRequestEncoding::BserV1)
                    | (2, StdinRequestEncoding::BserV2)
            ));
        }
    }

    #[test]
    fn stdin_request_rejects_invalid_or_incomplete_input() {
        for input in [
            b"".as_slice(),
            b" \n",
            b"{}",
            b"[\"version\"",
            b"[invalid]",
            b"\0",
            b"\0\x03",
            b"\0\x01",
            b"\0\x02",
        ] {
            assert!(decode_stdin_request(input).is_err(), "input: {input:?}");
        }
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn cli_root_validator_rejects_missing_root_argument() {
        let mut request = vec![json!("get-config")];
        let error = validate_cli_request(&mut request).unwrap_err();
        assert_eq!(error["version"], watchman::PROTOCOL_VERSION);
        assert_eq!(
            error["error"],
            "failed to validate command: wrong number of arguments"
        );
        assert_eq!(error["cli_validated"], true);
    }

    /// A BSER v1 PDU holding the array `["x"]`.
    #[cfg(any(unix, windows))]
    const BSER_V1_X: [u8; 14] = [
        0x00, 0x01, 0x05, 0x07, 0x00, 0x00, 0x00, 0x00, 0x03, 0x01, 0x02, 0x03, 0x01, b'x',
    ];

    #[cfg(any(unix, windows))]
    #[test]
    fn bser_frames_are_decoded_once_complete_across_reads() {
        let mut second = BSER_V1_X;
        second[13] = b'y';
        let mut buffer = BSER_V1_X.to_vec();
        buffer.extend_from_slice(&second[..5]);

        let responses = take_complete_responses(Framing::Bser, &mut buffer).unwrap();
        assert_eq!(responses, [json!(["x"])]);
        assert_eq!(buffer, &second[..5]);

        buffer.extend_from_slice(&second[5..]);
        let responses = take_complete_responses(Framing::Bser, &mut buffer).unwrap();
        assert_eq!(responses, [json!(["y"])]);
        assert_eq!(buffer, [] as [u8; 0]);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn malformed_bser_frame_header_fails_instead_of_waiting_for_more_data() {
        let mut buffer = vec![0xff, 0xff, 0xff];
        assert!(take_complete_responses(Framing::Bser, &mut buffer).is_err());
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn bser_text_is_shown_as_text_only_without_the_unicode_opcode() {
        // BSER v2 PDU holding `["x"]` with the given capability word.
        let v2 = |capabilities: u8| {
            let mut frame = vec![0x00, 0x02, capabilities, 0x00, 0x00, 0x00, 0x05, 0x07, 0x00];
            frame.extend_from_slice(&[0x00, 0x00, 0x00, 0x03, 0x01, 0x02, 0x03, 0x01, b'x']);
            frame
        };

        assert_eq!(decode_bser_response(&BSER_V1_X).unwrap(), json!(["x"]));
        assert_eq!(decode_bser_response(&v2(0x01)).unwrap(), json!(["x"]));

        let tagged = decode_bser_response(&v2(0x00)).unwrap();
        assert_eq!(
            watchman::protocol_value::as_byte_string(&tagged[0]),
            Some(b"x".to_vec())
        );
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn json_responses_are_split_on_newlines_and_a_final_unterminated_document_counts() {
        let mut buffer = b"{\"a\":1}\n\n{\"b\"".to_vec();
        let mut responses = take_complete_responses(Framing::JsonLines, &mut buffer).unwrap();
        assert_eq!(responses, [json!({"a": 1})]);
        assert_eq!(buffer, b"{\"b\"");

        buffer.extend_from_slice(b":2}");
        finish_responses(Framing::JsonLines, &buffer, &mut responses).unwrap();
        assert_eq!(responses, [json!({"a": 1}), json!({"b": 2})]);

        assert!(finish_responses(Framing::Bser, &BSER_V1_X[..5], &mut responses).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn missing_named_pipe_allows_daemon_spawn() {
        let error = watchman::Error::Connect {
            endpoint: std::path::PathBuf::from(r"\\.\pipe\missing-watchman-test"),
            source: Box::new(std::io::Error::from(std::io::ErrorKind::NotFound)),
        };

        assert!(super::error_allows_spawn(&error));
    }
}
