/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Request mode: `watchman COMMAND [ARGS...]` and `watchman -j` send one
//! request to the daemon, starting it when nobody answers, and print every
//! response in the requested encoding.

use std::io::{self, BufRead, Read, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::Context;
use serde_bser::BSER_MAGIC;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

use super::args::RequestCommand;
use crate::daemon::spawn_background;
use crate::protocol;
use crate::wire_codec::{self as codec, Encoding, NegotiatedEncoding, Rejected};
use crate::wire_value;
use watchman_client::{Endpoint, EndpointStream as Stream, connect_endpoint};

/// How long a request waits for the first byte of a response.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a request keeps listening once a response is arriving.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(2);

/// How a request ended, which the command-line tool reports as its exit status.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestOutcome {
    Done,
    /// The request failed the checks the CLI makes before connecting.
    Invalid,
}

impl RequestOutcome {
    pub fn exit_code(self) -> i32 {
        match self {
            Self::Done => 0,
            Self::Invalid => 1,
        }
    }
}

pub async fn run(request: RequestCommand) -> anyhow::Result<RequestOutcome> {
    let (mut values, stdin_encoding) = if request.json_stdin {
        let (encoding, values) = read_stdin_request(io::stdin().lock())?;
        (
            values,
            Some(encoding.format).filter(|format| *format != Encoding::Json),
        )
    } else {
        (argv_request(&request.words), None)
    };
    let server_encoding = request
        .server_encoding
        .or(stdin_encoding)
        .unwrap_or(Encoding::BserV1);
    let output = Output {
        encoding: request
            .output_encoding
            .or(stdin_encoding.filter(|_| !request.pretty))
            .unwrap_or(Encoding::Json),
        pretty: request.pretty,
        text_as_bytes: server_encoding != Encoding::BserV2,
    };

    if let Err(response) = validate_cli_request(&mut values) {
        output.write(vec![response])?;
        return Ok(RequestOutcome::Invalid);
    }

    let target = Target::of(&request)?;
    let mut stream = match connect(&target).await {
        Ok(stream) => stream,
        Err(err) => {
            // Nobody answering is the reason to start a daemon. Failing to use
            // the discovery file is too: the new daemon replaces it.
            let missing = connection_missing(&err);
            let no_spawn = request.daemon.no_spawn;
            if !no_spawn && (missing || !matches!(target, Target::Explicit(_))) {
                spawn_background(&request.daemon.spawn_args(target.spawn_path()))?;
                if values.is_empty() {
                    return Ok(RequestOutcome::Done);
                }
                connect(&target).await.with_context(|| {
                    format!("spawned a background daemon after the first connect failed ({err:#}), but could not connect")
                })?
            } else if no_spawn
                && !request.no_local
                && missing
                && protocol::supports_client_mode(&values)
            {
                let sockname = target.spawn_path().display().to_string();
                let responses = protocol::handle_client_mode_request(&values, &sockname)
                    .context("client mode not available for this command")?;
                output.write(responses)?;
                return Ok(RequestOutcome::Done);
            } else {
                return Err(err);
            }
        }
    };
    if values.is_empty() {
        return Ok(RequestOutcome::Done);
    }

    // Only `subscribe` produces a response that is followed by a notification
    // the server emits a tick later.
    let wait_for_unilateral = values.first().and_then(Value::as_str) == Some("subscribe");
    let payload = codec::encode_envelope(server_encoding.into(), Value::Array(values))?;
    stream.write_all(&payload).await?;
    let closed = read_responses(
        &mut stream,
        &output,
        request.persistent,
        wait_for_unilateral,
    )
    .await?;
    if request.persistent && closed {
        anyhow::bail!("watchman persistent session ended after server closed the connection");
    }
    Ok(RequestOutcome::Done)
}

fn argv_request(words: &[String]) -> Vec<Value> {
    words.iter().cloned().map(Value::String).collect()
}

/// Reads the request of `--json-command`: a JSON document or one BSER frame,
/// which ends the request without waiting for end of input.
fn read_stdin_request(
    mut reader: impl BufRead,
) -> anyhow::Result<(NegotiatedEncoding, Vec<Value>)> {
    let decoded = if reader.fill_buf()?.first() == Some(&BSER_MAGIC) {
        let frame = read_frame(&mut reader).context("failed to read the BSER request on stdin")?;
        codec::decode_request(&frame)
    } else {
        let value = serde_json::Deserializer::from_reader(reader)
            .into_iter::<Value>()
            .next()
            .transpose()
            .context("failed to parse stdin JSON request")?
            .context("--json-command expected a JSON array request on stdin")?;
        codec::json_request(value)
    };
    decoded.map_err(|Rejected { reply }| {
        let error = reply.as_ref().and_then(|reply| reply["error"].as_str());
        anyhow::anyhow!(error.unwrap_or("invalid BSER request on stdin").to_owned())
    })
}

fn read_frame(reader: &mut impl Read) -> anyhow::Result<Vec<u8>> {
    let mut buffer = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        if let Some(len) = codec::split_frame(&buffer)? {
            buffer.truncate(len);
            return Ok(buffer);
        }
        let read = reader.read(&mut chunk)?;
        if read == 0 {
            anyhow::bail!("the request ended before its frame was complete");
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
}

/// Checks a request the way upstream's CLI does before it connects: a command
/// that names a root needs one that resolves, and the daemon is sent the
/// canonical path.
fn validate_cli_request(request: &mut [Value]) -> Result<(), Value> {
    let Some(command) = request.first().and_then(Value::as_str) else {
        return Ok(());
    };
    if !protocol::takes_root(command) {
        return Ok(());
    }
    if request.len() < 2 {
        return Err(cli_validation_error("wrong number of arguments"));
    }

    let Some(path) = request.get(1).and_then(Value::as_str) else {
        return Err(cli_validation_error(
            "second argument must be a string expressing the path to the watch",
        ));
    };

    let resolved = std::fs::canonicalize(path).map_err(|err| {
        cli_validation_error(&format!(
            "Could not resolve {path} to the canonical watch path: {err}"
        ))
    })?;
    request[1] = Value::String(resolved.display().to_string());
    Ok(())
}

fn cli_validation_error(message: &str) -> Value {
    json!({
        "version": crate::PROTOCOL_VERSION,
        "error": format!("failed to validate command: {message}"),
        "cli_validated": true,
    })
}

/// Where a request goes.
enum Target {
    /// `--sockname`, `--named-pipe-path`, `WATCHMAN_SOCK`, or the Windows
    /// default pipe.
    Explicit(PathBuf),
    /// The socket the running daemon published, else the default socket.
    #[cfg(unix)]
    Discovered,
}

impl Target {
    #[cfg_attr(
        not(windows),
        expect(
            clippy::unnecessary_wraps,
            reason = "only the Windows default pipe lookup can fail"
        )
    )]
    fn of(request: &RequestCommand) -> anyhow::Result<Self> {
        #[cfg(unix)]
        let flag = request.sockname.clone();
        #[cfg(windows)]
        let flag = request.daemon.named_pipe_path.clone();
        if let Some(endpoint) =
            flag.or_else(|| std::env::var_os("WATCHMAN_SOCK").map(PathBuf::from))
        {
            return Ok(Self::Explicit(endpoint));
        }
        #[cfg(unix)]
        return Ok(Self::Discovered);
        #[cfg(windows)]
        return crate::daemon::default_named_pipe_path().map(Self::Explicit);
    }

    /// Where a daemon started for this request listens.
    fn spawn_path(&self) -> PathBuf {
        match self {
            Self::Explicit(path) => path.clone(),
            #[cfg(unix)]
            Self::Discovered => crate::daemon::default_socket_path(),
        }
    }
}

async fn connect(target: &Target) -> anyhow::Result<Stream> {
    match target {
        Target::Explicit(path) => connect_endpoint(&Endpoint::from_path(path))
            .await
            .with_context(|| format!("failed to connect to watchman at {}", path.display())),
        #[cfg(unix)]
        Target::Discovered => connect_discovered().await,
    }
}

/// Connects to the socket the daemon published, else to the default socket.
#[cfg(unix)]
async fn connect_discovered() -> anyhow::Result<Stream> {
    let discovered = crate::daemon::read_discovery_socket_path();
    let mut candidates = discovered.iter().cloned().collect::<Vec<_>>();
    let default_socket = crate::daemon::default_socket_path();
    if !candidates.contains(&default_socket) && default_socket.exists() {
        candidates.push(default_socket);
    }

    let mut last_error = None;
    for socket in candidates {
        match connect_endpoint(&Endpoint::from_path(&socket)).await {
            Ok(stream) => return Ok(stream),
            Err(err) => last_error = Some((socket, err)),
        }
    }
    match last_error {
        Some((socket, err)) => Err(err).with_context(|| {
            format!(
                "failed to connect to watchman socket at {}",
                socket.display()
            )
        }),
        None => Err(discovered
            .err()
            .unwrap_or_else(|| anyhow::anyhow!("no watchman socket found"))),
    }
}

/// Whether nothing is listening, as opposed to a listener that refused us.
fn connection_missing(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause.downcast_ref::<io::Error>().is_some_and(|err| {
            matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            )
        })
    })
}

/// Reads and prints responses until the server has said all it will. Returns
/// whether the server closed the connection.
async fn read_responses(
    stream: &mut (impl AsyncRead + Unpin),
    output: &Output,
    persistent: bool,
    wait_for_unilateral: bool,
) -> anyhow::Result<bool> {
    let deadline = Instant::now() + RESPONSE_TIMEOUT;
    let mut printed = false;
    let mut buffer = Vec::new();
    let mut responses = Vec::new();
    let mut chunk = [0; 4096];
    let mut closed = false;
    loop {
        let read = if persistent {
            stream.read(&mut chunk).await?
        } else {
            // The response limit bounds the wait for the first byte; once bytes
            // are arriving, only a stall ends the read.
            let wait = if buffer.is_empty() && responses.is_empty() {
                deadline.saturating_duration_since(Instant::now())
            } else {
                SETTLE_TIMEOUT
            };
            match tokio::time::timeout(wait, stream.read(&mut chunk)).await {
                Ok(read) => read?,
                Err(_) if responses.is_empty() => {
                    anyhow::bail!("timed out waiting for a response from the watchman server")
                }
                Err(_) => break,
            }
        };
        if read == 0 {
            closed = true;
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        take_responses(&mut buffer, &mut responses)?;
        if persistent {
            if !responses.is_empty() {
                output.write(std::mem::take(&mut responses))?;
                printed = true;
            }
        } else if !responses.is_empty()
            && buffer.is_empty()
            && (!wait_for_unilateral || has_unilateral_envelope(&responses))
        {
            break;
        }
    }

    // Bytes left when the stream stops: an unterminated JSON document is a
    // response, a partial BSER frame is not.
    if buffer.first() == Some(&BSER_MAGIC) {
        anyhow::bail!("watchman server returned an incomplete BSER response frame");
    }
    if !buffer.is_empty() {
        responses.push(codec::decode_envelope(&buffer)?);
    }
    if !printed && responses.is_empty() {
        anyhow::bail!("watchman server closed the connection without replying");
    }
    output.write(responses)?;
    Ok(closed)
}

/// Moves every complete response at the front of `buffer` into `responses`.
fn take_responses(buffer: &mut Vec<u8>, responses: &mut Vec<Value>) -> anyhow::Result<()> {
    while let Some(len) = codec::split_response_frame(buffer).context("invalid response framing")? {
        let frame = buffer.drain(..len).collect::<Vec<_>>();
        if !frame.trim_ascii().is_empty() {
            responses.push(codec::decode_envelope(&frame)?);
        }
    }
    Ok(())
}

fn has_unilateral_envelope(responses: &[Value]) -> bool {
    responses
        .iter()
        .any(|response| response.get("unilateral").and_then(Value::as_bool) == Some(true))
}

/// How responses are written to stdout.
struct Output {
    encoding: Encoding,
    pretty: bool,
    /// BSER v2 output of a response that did not come from a BSER v2 server
    /// writes text as byte strings, as Watchman's client renderer does.
    text_as_bytes: bool,
}

impl Output {
    fn write(&self, responses: Vec<Value>) -> anyhow::Result<()> {
        let mut stdout = io::stdout().lock();
        for response in responses {
            stdout.write_all(&self.render(response)?)?;
        }
        stdout.flush()?;
        Ok(())
    }

    fn render(&self, response: Value) -> anyhow::Result<Vec<u8>> {
        match self.encoding {
            Encoding::Json if self.pretty => codec::encode_pretty_json_envelope(response),
            Encoding::BserV2 if self.text_as_bytes => codec::encode_envelope(
                Encoding::BserV2.into(),
                wire_value::text_as_byte_strings(response),
            ),
            encoding => codec::encode_envelope(encoding.into(), response),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufReader, Cursor};

    use serde_json::json;

    use super::*;

    #[test]
    fn stdin_request_finishes_without_eof() {
        struct OpenStdin;

        impl Read for OpenStdin {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("request parser waited for stdin EOF"))
            }
        }

        let request = vec![json!("version")];
        let cases = [
            (br#"["version"]"#.to_vec(), Encoding::Json),
            (b"[\n  \"version\"\n]\n".to_vec(), Encoding::Json),
            (
                serde_bser::serialize_v1(Vec::new(), &request).unwrap(),
                Encoding::BserV1,
            ),
            (
                serde_bser::serialize(Vec::new(), &request).unwrap(),
                Encoding::BserV2,
            ),
        ];
        for (input, expected) in cases {
            let reader =
                BufReader::with_capacity(1, std::io::Read::chain(Cursor::new(input), OpenStdin));
            let (encoding, decoded) = read_stdin_request(reader).unwrap();
            assert_eq!(decoded, request);
            assert_eq!(encoding.format, expected);
        }
    }

    #[test]
    fn stdin_request_rejects_invalid_or_incomplete_input() {
        for input in [
            b"".as_slice(),
            b" \n",
            b"{}",
            b"[]",
            b"[\"version\"",
            b"[invalid]",
            b"\0",
            b"\0\x03",
            b"\0\x01",
            b"\0\x02",
        ] {
            assert!(read_stdin_request(input).is_err(), "input: {input:?}");
        }
    }

    #[test]
    fn a_root_argument_that_is_not_a_path_is_rejected() {
        let mut request = vec![json!("get-config"), json!(1)];
        let error = validate_cli_request(&mut request).unwrap_err();
        assert!(
            error["error"]
                .as_str()
                .is_some_and(|error| error.contains("expressing the path to the watch")),
            "{error}"
        );
    }

    #[test]
    fn commands_without_a_root_are_not_validated() {
        for request in [vec![json!("debug-status")], vec![json!("version")], vec![]] {
            let mut request = request;
            assert!(validate_cli_request(&mut request).is_ok());
        }
    }

    #[test]
    fn responses_are_taken_once_complete_across_reads() {
        let encode = |name: &str| {
            codec::encode_envelope(Encoding::BserV1.into(), json!({ "name": name })).unwrap()
        };
        let (first, second) = (encode("x"), encode("y"));
        let mut buffer = first.clone();
        buffer.extend_from_slice(&second[..5]);
        let mut responses = Vec::new();

        take_responses(&mut buffer, &mut responses).unwrap();
        assert_eq!(responses, [json!({"name": "x"})]);
        assert_eq!(buffer, &second[..5]);

        buffer.extend_from_slice(&second[5..]);
        take_responses(&mut buffer, &mut responses).unwrap();
        assert_eq!(responses, [json!({"name": "x"}), json!({"name": "y"})]);
        assert_eq!(buffer, [] as [u8; 0]);
    }

    #[test]
    fn json_responses_are_split_on_newlines_and_blank_lines_are_skipped() {
        let mut buffer = b"{\"a\":1}\n\n{\"b\"".to_vec();
        let mut responses = Vec::new();

        take_responses(&mut buffer, &mut responses).unwrap();

        assert_eq!(responses, [json!({"a": 1})]);
        assert_eq!(buffer, b"{\"b\"");
    }

    #[test]
    fn a_malformed_bser_header_fails_instead_of_waiting_for_more_data() {
        let mut buffer = vec![0, 1, 0xff, 0xff, 0xff];
        assert!(take_responses(&mut buffer, &mut Vec::new()).is_err());
    }

    #[tokio::test]
    async fn an_unterminated_final_json_document_is_a_response() {
        let output = Output {
            encoding: Encoding::Json,
            pretty: false,
            text_as_bytes: false,
        };
        let mut stream = Cursor::new(b"{\"b\":2}".to_vec());

        let closed = read_responses(&mut stream, &output, false, false)
            .await
            .unwrap();

        assert!(closed);
    }

    #[tokio::test]
    async fn a_partial_bser_frame_at_end_of_stream_is_an_error() {
        let output = Output {
            encoding: Encoding::Json,
            pretty: false,
            text_as_bytes: false,
        };
        let frame = codec::encode_envelope(Encoding::BserV1.into(), json!({"a": 1})).unwrap();
        let mut stream = Cursor::new(frame[..frame.len() - 1].to_vec());

        let err = read_responses(&mut stream, &output, false, false)
            .await
            .unwrap_err();

        assert!(err.to_string().contains("incomplete BSER"), "{err:#}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_response_still_arriving_after_the_response_timeout_is_read_to_the_end() {
        let output = Output {
            encoding: Encoding::Json,
            pretty: false,
            text_as_bytes: false,
        };
        let (mut server, mut client) = tokio::io::duplex(64);
        let writer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(29)).await;
            server.write_all(b"{\"a\":").await.unwrap();
            tokio::time::sleep(Duration::from_millis(1500)).await;
            server.write_all(b"1}\n").await.unwrap();
        });

        let closed = read_responses(&mut client, &output, false, false)
            .await
            .unwrap();

        writer.await.unwrap();
        assert!(!closed);
    }

    #[tokio::test(start_paused = true)]
    async fn silence_past_the_response_timeout_is_a_timeout() {
        let output = Output {
            encoding: Encoding::Json,
            pretty: false,
            text_as_bytes: false,
        };
        let (_server, mut client) = tokio::io::duplex(64);

        let err = read_responses(&mut client, &output, false, false)
            .await
            .unwrap_err();

        assert!(err.to_string().contains("timed out"), "{err:#}");
    }

    #[test]
    fn a_missing_or_refused_endpoint_is_missing_but_other_failures_are_not() {
        let missing = |kind| {
            connection_missing(
                &anyhow::Error::new(io::Error::from(kind)).context("failed to connect"),
            )
        };
        assert!(missing(io::ErrorKind::NotFound));
        assert!(missing(io::ErrorKind::ConnectionRefused));
        assert!(!missing(io::ErrorKind::PermissionDenied));
    }
}
