/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use anyhow::Context;
use watchman::args::Args;
use watchman::args::Cli;
use watchman::args::Command;
use watchman::args::Invocation;
use watchman::args::RequestCommand;
use watchman::args::RequestOutputEncoding;
use watchman::args::RequestServerEncoding;
use watchman::args::parse_compat_invocation;
use watchman::daemon::{run_foreground, spawn_background};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    run_main().await
}

async fn run_main() -> anyhow::Result<()> {
    let argv = std::env::args_os().collect::<Vec<_>>();
    if should_print_version(&argv) {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let cli = match Cli::from_iter_safe(argv.clone()) {
        Ok(cli) => cli,
        Err(err) => match parse_compat_invocation(argv) {
            Some(Ok(invocation)) => return dispatch(invocation).await,
            Some(Err(parse_err)) => {
                eprintln!("{parse_err}");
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

async fn dispatch(invocation: Invocation) -> anyhow::Result<()> {
    match invocation {
        Invocation::Command(Command::Audit(cmd)) => cmd.run().await,
        Invocation::Command(Command::Rage(cmd)) => cmd.run().await,
        Invocation::Request(request) => run_request(request),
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
fn run_request(mut request: RequestCommand) -> anyhow::Result<()> {
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::time::Duration;

    let mut request_value = build_request(&mut request)?;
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

    let (_socket, mut stream) = match explicit_socket {
        Some(socket) => {
            let stream = match UnixStream::connect(&socket) {
                Ok(stream) => stream,
                Err(err) if allow_spawn && error_kind_allows_spawn(&err) => {
                    spawn_requested_daemon(&request)?;
                    if is_null_request {
                        return Ok(());
                    }
                    UnixStream::connect(&socket).map_err(|connect_err| {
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
            };
            (socket, stream)
        }
        None => match connect_existing_request_socket() {
            Ok(result) => result,
            Err(err) if allow_spawn => {
                spawn_requested_daemon(&request)?;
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

    let payload = match request.server_encoding {
        RequestServerEncoding::Json => {
            let mut payload = serde_json::to_vec(&request_value)?;
            payload.push(b'\n');
            payload
        }
        RequestServerEncoding::Bser => encode_bser_v1(&request_value)?,
        RequestServerEncoding::BserV2 => serde_bser::ser::serialize(Vec::new(), &request_value)?,
    };
    stream.write_all(&payload)?;
    let (responses, closed) = match request.server_encoding {
        RequestServerEncoding::Json => read_json_responses(&mut stream)?,
        RequestServerEncoding::Bser | RequestServerEncoding::BserV2 => {
            read_bser_responses(&mut stream)?
        }
    };
    write_cli_responses(&request, responses)?;
    if request.persistent && closed {
        anyhow::bail!("watchman persistent session ended after server closed the socket");
    }

    Ok(())
}

#[cfg(unix)]
fn connect_existing_request_socket()
-> anyhow::Result<(std::path::PathBuf, std::os::unix::net::UnixStream)> {
    use std::os::unix::net::UnixStream;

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
        match UnixStream::connect(&socket) {
            Ok(stream) => return Ok((socket, stream)),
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

#[cfg(unix)]
fn spawn_requested_daemon(request: &RequestCommand) -> anyhow::Result<()> {
    spawn_background(Args {
        foreground: false,
        inetd: false,
        no_site_spawner: request.no_site_spawner,
        unix_listener_path: request_socket_path(request),
        named_pipe_path: request.named_pipe_path.clone(),
        logfile: request.logfile.clone(),
        log_level: request.log_level,
        statefile: request.statefile.clone(),
        no_save_state: request.no_save_state,
        pidfile: request.pidfile.clone(),
    })
}

#[cfg(unix)]
fn request_socket_path(request: &RequestCommand) -> std::path::PathBuf {
    request
        .sockname
        .clone()
        .unwrap_or_else(watchman::daemon::default_socket_path)
}

#[cfg(not(unix))]
fn run_request(_request: RequestCommand) -> anyhow::Result<()> {
    anyhow::bail!("watchman CLI request mode currently supports Unix domain sockets only")
}

#[cfg(unix)]
fn encode_bser_v1(value: &impl serde::Serialize) -> anyhow::Result<Vec<u8>> {
    let v2 = serde_bser::ser::serialize(Vec::new(), value)?;
    let (payload_len, payload_offset) = parse_bser_int(&v2, 6)
        .ok_or_else(|| anyhow::anyhow!("serialized BSER payload missing length header"))?;
    if payload_len < 0 {
        anyhow::bail!("serialized BSER payload has negative length: {payload_len}");
    }

    let payload_len = usize::try_from(payload_len)
        .map_err(|_| anyhow::anyhow!("serialized BSER payload length out of range"))?;
    let payload_end = payload_offset
        .checked_add(payload_len)
        .ok_or_else(|| anyhow::anyhow!("serialized BSER payload length overflow"))?;
    let payload = v2
        .get(payload_offset..payload_end)
        .ok_or_else(|| anyhow::anyhow!("serialized BSER payload shorter than advertised"))?;

    let payload_len = i32::try_from(payload.len())
        .map_err(|_| anyhow::anyhow!("serialized BSER payload too large for v1"))?;
    let mut v1 = Vec::with_capacity(payload.len() + 7);
    v1.extend_from_slice(&[0, 1, 0x05]);
    v1.extend_from_slice(&payload_len.to_le_bytes());
    v1.extend_from_slice(payload);
    Ok(v1)
}

fn build_request(request: &mut RequestCommand) -> anyhow::Result<Vec<serde_json::Value>> {
    if request.json_stdin {
        let mut stdin = std::io::stdin().lock();
        let mut payload = Vec::new();
        std::io::Read::read_to_end(&mut stdin, &mut payload)?;
        if payload.iter().all(|byte| byte.is_ascii_whitespace()) {
            anyhow::bail!("--json-command expected a JSON array request on stdin");
        }
        let (request_value, input_encoding) = decode_stdin_request(&payload)?;
        if !request.server_encoding_explicit {
            request.server_encoding = match input_encoding {
                StdinRequestEncoding::Json => request.server_encoding,
                StdinRequestEncoding::BserV1 => RequestServerEncoding::Bser,
                StdinRequestEncoding::BserV2 => RequestServerEncoding::BserV2,
            };
        }
        if !request.output_encoding_explicit && !request.pretty {
            request.output_encoding = match input_encoding {
                StdinRequestEncoding::Json => request.output_encoding,
                StdinRequestEncoding::BserV1 => RequestOutputEncoding::Bser,
                StdinRequestEncoding::BserV2 => RequestOutputEncoding::BserV2,
            };
        }
        return Ok(request_value);
    }

    if request.command.is_empty() && request.args.is_empty() {
        return Ok(Vec::new());
    }

    let mut values = Vec::with_capacity(request.args.len() + 1);
    values.push(serde_json::Value::String(request.command.clone()));
    values.extend(
        request
            .args
            .iter()
            .map(|arg| serde_json::Value::String(arg.clone())),
    );
    Ok(values)
}

#[cfg(unix)]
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

#[cfg(unix)]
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

#[cfg(unix)]
fn cli_validation_error(message: &str) -> serde_json::Value {
    serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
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
    payload: &[u8],
) -> anyhow::Result<(Vec<serde_json::Value>, StdinRequestEncoding)> {
    if let Ok(value) = serde_json::from_slice::<serde_json::Value>(payload) {
        let serde_json::Value::Array(request) = value else {
            anyhow::bail!("--json-command expected a JSON array request on stdin");
        };
        return Ok((request, StdinRequestEncoding::Json));
    }

    let (request, input_encoding) = decode_bser_request(payload).context(
        "failed to parse stdin JSON or BSER request; --json-command expected a JSON array or BSER request on stdin",
    )?;
    Ok((request, input_encoding))
}

fn decode_bser_request(
    data: &[u8],
) -> anyhow::Result<(Vec<serde_json::Value>, StdinRequestEncoding)> {
    let (data, encoding) = normalize_bser_request(data)?;
    let request: Vec<serde_bser::value::Value> = serde_bser::from_slice(&data)?;
    Ok((
        request
            .into_iter()
            .map(bser_value_to_json)
            .collect::<anyhow::Result<Vec<_>>>()?,
        encoding,
    ))
}

fn bser_value_to_json(value: serde_bser::value::Value) -> anyhow::Result<serde_json::Value> {
    Ok(match value {
        serde_bser::value::Value::Array(values) => serde_json::Value::Array(
            values
                .into_iter()
                .map(bser_value_to_json)
                .collect::<anyhow::Result<Vec<_>>>()?,
        ),
        serde_bser::value::Value::Object(entries) => serde_json::Value::Object(
            entries
                .into_iter()
                .map(|(key, value)| Ok((key, bser_value_to_json(value)?)))
                .collect::<anyhow::Result<serde_json::Map<String, serde_json::Value>>>()?,
        ),
        serde_bser::value::Value::ByteString(bytes) => serde_json::Value::String(bytes.try_into()?),
        serde_bser::value::Value::Integer(number) => serde_json::Value::Number(number.into()),
        serde_bser::value::Value::Real(number) => serde_json::Number::from_f64(number)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        serde_bser::value::Value::Bool(value) => serde_json::Value::Bool(value),
        serde_bser::value::Value::Null => serde_json::Value::Null,
        serde_bser::value::Value::Utf8String(text) => serde_json::Value::String(text),
    })
}

fn normalize_bser_request(data: &[u8]) -> anyhow::Result<(Vec<u8>, StdinRequestEncoding)> {
    match data.get(..2) {
        Some([0, 1]) => {
            let mut normalized = Vec::with_capacity(data.len() + 4);
            normalized.extend_from_slice(&[0, 2, 0, 0, 0, 0]);
            normalized.extend_from_slice(&data[2..]);
            Ok((normalized, StdinRequestEncoding::BserV1))
        }
        Some([0, 2]) => Ok((data.to_vec(), StdinRequestEncoding::BserV2)),
        Some(magic) => anyhow::bail!("invalid BSER header: {magic:?}"),
        None => anyhow::bail!("empty BSER request"),
    }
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
            .is_some_and(|io_err| error_kind_allows_spawn(io_err))
    })
}

#[cfg(unix)]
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

#[cfg(unix)]
fn write_cli_responses(
    request: &RequestCommand,
    responses: Vec<serde_json::Value>,
) -> anyhow::Result<()> {
    use std::io::Write;

    match request.output_encoding {
        RequestOutputEncoding::Json => {
            for response in responses {
                let text = if request.pretty {
                    serde_json::to_string_pretty(&response)?
                } else {
                    serde_json::to_string(&response)?
                };
                println!("{text}");
            }
        }
        RequestOutputEncoding::Bser | RequestOutputEncoding::BserV2 => {
            let mut stdout = std::io::stdout();
            for response in responses {
                let payload = match request.output_encoding {
                    RequestOutputEncoding::Bser => encode_bser_v1(&response)?,
                    RequestOutputEncoding::BserV2 => {
                        serde_bser::ser::serialize(Vec::new(), &response)?
                    }
                    RequestOutputEncoding::Json => unreachable!("JSON handled above"),
                };
                stdout.write_all(&payload)?;
            }
        }
    }

    Ok(())
}

#[cfg(unix)]
fn read_json_responses(
    stream: &mut std::os::unix::net::UnixStream,
) -> anyhow::Result<(Vec<serde_json::Value>, bool)> {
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
                while let Some(newline) = buffer.iter().position(|byte| *byte == b'\n') {
                    let line = buffer.drain(..=newline).collect::<Vec<_>>();
                    let line = &line[..line.len() - 1];
                    if line.is_empty() {
                        continue;
                    }
                    responses.push(serde_json::from_slice(line)?);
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
    }

    if !buffer.is_empty() {
        responses.push(serde_json::from_slice(&buffer)?);
    }
    if responses.is_empty() {
        anyhow::bail!("watchman server closed the socket without replying");
    }
    Ok((responses, closed))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[cfg(unix)]
    use super::{cli_validation_error, validate_cli_request};

    #[cfg(unix)]
    #[test]
    fn cli_validation_errors_include_cli_validated_marker() {
        let error = cli_validation_error("wrong number of arguments");
        assert_eq!(error["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(
            error["error"],
            "failed to validate command: wrong number of arguments"
        );
        assert_eq!(error["cli_validated"], true);
    }

    #[cfg(unix)]
    #[test]
    fn cli_root_validator_rejects_missing_root_argument() {
        let mut request = vec![json!("get-config")];
        let error = validate_cli_request(&mut request).unwrap_err();
        assert_eq!(
            error["error"],
            "failed to validate command: wrong number of arguments"
        );
        assert_eq!(error["cli_validated"], true);
    }
}

#[cfg(unix)]
fn read_bser_responses(
    stream: &mut std::os::unix::net::UnixStream,
) -> anyhow::Result<(Vec<serde_json::Value>, bool)> {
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
                while let Some(frame_len) = bser_frame_len(&buffer) {
                    if buffer.len() < frame_len {
                        break;
                    }
                    let frame = buffer.drain(..frame_len).collect::<Vec<_>>();
                    responses.push(decode_bser_response(&frame)?);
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
    }

    if !buffer.is_empty() {
        anyhow::bail!("watchman server returned an incomplete BSER response frame");
    }
    if responses.is_empty() {
        anyhow::bail!("watchman server closed the socket without replying");
    }
    Ok((responses, closed))
}

#[cfg(unix)]
fn decode_bser_response(frame: &[u8]) -> anyhow::Result<serde_json::Value> {
    let normalized = match frame.get(..2) {
        Some([0, 1]) => {
            let mut normalized = Vec::with_capacity(frame.len() + 4);
            normalized.extend_from_slice(&[0, 2, 0, 0, 0, 0]);
            normalized.extend_from_slice(&frame[2..]);
            normalized
        }
        Some([0, 2]) => frame.to_vec(),
        Some(magic) => anyhow::bail!("invalid BSER header: {magic:?}"),
        None => anyhow::bail!("empty BSER response"),
    };
    let value: serde_bser::value::Value = serde_bser::from_slice(&normalized)?;
    bser_value_to_json(value)
}

#[cfg(unix)]
fn bser_frame_len(buffer: &[u8]) -> Option<usize> {
    if buffer.len() < 2 {
        return None;
    }
    let len_offset = match &buffer[..2] {
        [0, 1] => 2,
        [0, 2] => 6,
        _ => return None,
    };
    let (payload_len, payload_offset) = parse_bser_int(buffer, len_offset)?;
    if payload_len < 0 {
        return None;
    }
    payload_offset.checked_add(payload_len as usize)
}

#[cfg(unix)]
fn parse_bser_int(buffer: &[u8], offset: usize) -> Option<(i64, usize)> {
    let opcode = *buffer.get(offset)?;
    match opcode {
        0x03 => Some((
            i8::from_le_bytes([*buffer.get(offset + 1)?]) as i64,
            offset + 2,
        )),
        0x04 => {
            let end = offset + 3;
            let bytes: [u8; 2] = buffer.get(offset + 1..end)?.try_into().ok()?;
            Some((i16::from_le_bytes(bytes) as i64, end))
        }
        0x05 => {
            let end = offset + 5;
            let bytes: [u8; 4] = buffer.get(offset + 1..end)?.try_into().ok()?;
            Some((i32::from_le_bytes(bytes) as i64, end))
        }
        0x06 => {
            let end = offset + 9;
            let bytes: [u8; 8] = buffer.get(offset + 1..end)?.try_into().ok()?;
            Some((i64::from_le_bytes(bytes), end))
        }
        _ => None,
    }
}
