//! The wire codec shared by every request/response peer: framing a byte stream
//! into requests, decoding a request, and encoding an envelope.

use anyhow::anyhow;
use serde_bser::frame::{FrameHeader, Limits, complete_frame_len};
use serde_bser::{BSER_CAP_DISABLE_UNICODE, BSER_MAGIC, BSER_VERSION_1, BSER_VERSION_2};
use serde_json::{Value, json};

use crate::wire_value;

/// The wire encodings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Encoding {
    Json,
    BserV1,
    BserV2,
}

/// The encoding a client asked for, with the BSER v2 capability bits its
/// request header carried.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NegotiatedEncoding {
    pub format: Encoding,
    pub capabilities: u32,
}

impl NegotiatedEncoding {
    fn bser(header: FrameHeader) -> Self {
        if header.version == BSER_VERSION_1 {
            Encoding::BserV1.into()
        } else {
            Self {
                format: Encoding::BserV2,
                capabilities: header.capabilities,
            }
        }
    }
}

impl From<Encoding> for NegotiatedEncoding {
    fn from(format: Encoding) -> Self {
        Self {
            format,
            capabilities: 0,
        }
    }
}

/// A request that could not be decoded. `reply` is the JSON error envelope to
/// send before closing; upstream closes a BSER connection without a response
/// on a malformed request but answers a malformed JSON request.
#[derive(Debug)]
pub struct Rejected {
    pub reply: Option<Value>,
}

pub(crate) const REQUEST_TOO_LARGE: &str = "request frame exceeds maximum size";

/// Length of the first complete request in `buffer`, or `None` while more
/// bytes are needed. A request is a BSER frame or a line of JSON no larger than
/// [`Limits::REQUEST`] allows.
pub fn split_frame(buffer: &[u8]) -> anyhow::Result<Option<usize>> {
    split(buffer, Limits::REQUEST)
}

/// As [`split_frame`] for a response, which is not size limited.
pub fn split_response_frame(buffer: &[u8]) -> anyhow::Result<Option<usize>> {
    split(buffer, Limits::RESPONSE)
}

fn split(buffer: &[u8], limits: Limits) -> anyhow::Result<Option<usize>> {
    let Some(first) = buffer.first() else {
        return Ok(None);
    };
    if *first == BSER_MAGIC {
        return complete_frame_len(buffer, limits).map_err(|error| match error {
            serde_bser::Error::DeLengthTooLarge { .. } => anyhow!(REQUEST_TOO_LARGE),
            error => anyhow!(error),
        });
    }
    let Some(newline) = buffer.iter().position(|byte| *byte == b'\n') else {
        if buffer.len() >= limits.max_frame_bytes {
            return Err(anyhow!(REQUEST_TOO_LARGE));
        }
        return Ok(None);
    };
    let request_len = newline + 1;
    if request_len > limits.max_frame_bytes {
        return Err(anyhow!(REQUEST_TOO_LARGE));
    }
    Ok(Some(request_len))
}

/// The wire text of a request that is not a command.
pub(crate) fn command_validation_error(message: &str) -> String {
    format!("watchman::CommandValidationError: failed to validate command: {message}")
}

/// The command a request names, or why it names none.
pub(crate) fn command_name(request: &[Value]) -> Result<&str, &'static str> {
    request
        .first()
        .ok_or("invalid command (expected an array with some elements!)")?
        .as_str()
        .ok_or("invalid command: expected element 0 to be the command name")
}

/// Checks that `request` is a non-empty array naming a command.
fn parse_request(request: Value) -> Result<Vec<Value>, &'static str> {
    let Value::Array(request) = request else {
        return Err("invalid command (expected an array with some elements!)");
    };
    command_name(&request)?;
    Ok(request)
}

/// Decodes one framed request into its encoding and the command array.
pub fn decode_request(data: &[u8]) -> Result<(NegotiatedEncoding, Vec<Value>), Rejected> {
    if matches!(data, [BSER_MAGIC, BSER_VERSION_1 | BSER_VERSION_2, ..]) {
        let silent = |_| Rejected { reply: None };
        let (request, header): (serde_bser::value::Value, _) =
            serde_bser::from_slice_with_header(data).map_err(silent)?;
        let mut request = wire_value::from_bser_response(request, false);
        wire_value::normalize_request_text(&mut request);
        let request = parse_request(request).map_err(|_| Rejected { reply: None })?;
        return Ok((NegotiatedEncoding::bser(header), request));
    }

    let value = parse_json(data).map_err(|message| Rejected {
        reply: Some(json!({
            "version": crate::PROTOCOL_VERSION,
            "error": message,
        })),
    })?;
    json_request(value)
}

/// Validates a request already parsed from JSON text.
pub fn json_request(value: Value) -> Result<(NegotiatedEncoding, Vec<Value>), Rejected> {
    let request =
        parse_request(wire_value::from_json_value(value)).map_err(|message| Rejected {
            reply: Some(json!({
                "version": crate::PROTOCOL_VERSION,
                "error": command_validation_error(message),
            })),
        })?;
    Ok((Encoding::Json.into(), request))
}

/// Decodes one framed response or notification: the client half of
/// [`encode_envelope`].
pub fn decode_envelope(frame: &[u8]) -> anyhow::Result<Value> {
    if frame.first() != Some(&BSER_MAGIC) {
        return Ok(wire_value::from_json_value(serde_json::from_slice(frame)?));
    }
    let (value, header): (serde_bser::value::Value, _) =
        serde_bser::from_slice_with_limits(frame, Limits::RESPONSE)?;
    // With no Unicode-string opcode (BSER v1, or v2 with Unicode disabled) a
    // byte string is the only string type, so valid UTF-8 can be projected to
    // text for display. For a v2 frame with Unicode enabled a byte string is
    // real data and keeps its tag.
    let bytes_are_text =
        header.version == BSER_VERSION_1 || header.capabilities & BSER_CAP_DISABLE_UNICODE != 0;
    Ok(wire_value::from_bser_response(value, bytes_are_text))
}

/// Parses a JSON request, describing a failure the way upstream does
/// (`invalid json at position N: reason`).
fn parse_json(data: &[u8]) -> Result<Value, String> {
    let input = std::str::from_utf8(data)
        .map_err(|err| format!("invalid json at position {}: {err}", err.valid_up_to()))?;
    serde_json::from_str(input.trim()).map_err(|err| {
        let rendered = err.to_string();
        let location = format!(" at line {} column {}", err.line(), err.column());
        let reason = rendered.strip_suffix(&location).unwrap_or(&rendered);
        format!(
            "invalid json at position {}: {reason}",
            json_error_position(input, &err)
        )
    })
}

fn json_error_position(input: &str, err: &serde_json::Error) -> usize {
    input
        .split_inclusive('\n')
        .take(err.line().saturating_sub(1))
        .map(str::len)
        .sum::<usize>()
        + err.column()
}

/// Encodes `envelope` for the wire in `encoding`.
pub fn encode_envelope(
    encoding: NegotiatedEncoding,
    mut envelope: Value,
) -> anyhow::Result<Vec<u8>> {
    match encoding.format {
        Encoding::Json => {
            let mut text = serde_json::to_vec(&json_envelope(envelope))?;
            text.push(b'\n');
            Ok(text)
        }
        Encoding::BserV1 => {
            use_byte_sockname(&mut envelope);
            Ok(serde_bser::serialize_with_options(
                Vec::new(),
                wire_value::ByteAware::new(&envelope),
                serde_bser::SerializerOptions::v1(),
            )?)
        }
        Encoding::BserV2 => {
            use_byte_sockname(&mut envelope);
            let options = if envelope.get("error").is_some() {
                serde_bser::SerializerOptions::v2_error(encoding.capabilities)
            } else {
                serde_bser::SerializerOptions::v2(encoding.capabilities)
            };
            Ok(serde_bser::serialize_with_options(
                Vec::new(),
                wire_value::ByteAware::new(&envelope),
                options,
            )?)
        }
    }
}

/// Encodes `envelope` as indented JSON text.
pub fn encode_pretty_json_envelope(envelope: Value) -> anyhow::Result<Vec<u8>> {
    let mut text = serde_json::to_vec_pretty(&json_envelope(envelope))?;
    text.push(b'\n');
    Ok(text)
}

fn json_envelope(mut envelope: Value) -> Value {
    use_text_sockname(&mut envelope);
    wire_value::into_json_value(envelope)
}

/// Watchman's BSER `get-sockname` response carries the socket path as a byte
/// string even when that path is valid UTF-8. JSON responses retain text.
fn use_byte_sockname(envelope: &mut Value) {
    let Some(sockname) = envelope.get_mut("sockname") else {
        return;
    };
    if let Some(text) = sockname.as_str() {
        *sockname = wire_value::byte_string_value(text.as_bytes());
    }
}

/// The inverse of [`use_byte_sockname`] for a response decoded from BSER.
fn use_text_sockname(envelope: &mut Value) {
    let Some(sockname) = envelope.get_mut("sockname") else {
        return;
    };
    if let Some(text) =
        wire_value::as_byte_string(sockname).and_then(|bytes| String::from_utf8(bytes).ok())
    {
        *sockname = Value::String(text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_bser::frame::MAX_FRAME_BYTES;
    use serde_bser::{BSER_INT32, BSER_INT64};

    #[test]
    fn splits_json_requests_on_newline() {
        assert_eq!(split_frame(b"[\"get-pid\"]\nrest").unwrap(), Some(12));
    }

    #[test]
    fn daemon_framing_replays_fragmented_and_coalesced_protocol_corpus_frames() {
        let success =
            hex::decode(include_str!("../../../tests/protocol-corpus/success-envelope.hex").trim())
                .unwrap();
        let error =
            hex::decode(include_str!("../../../tests/protocol-corpus/error-envelope.hex").trim())
                .unwrap();

        for split_at in 0..success.len() {
            assert_eq!(split_frame(&success[..split_at]).unwrap(), None);
        }
        assert_eq!(split_frame(&success).unwrap(), Some(success.len()));

        let mut coalesced = success;
        coalesced.extend_from_slice(&error);
        assert_eq!(
            split_frame(&coalesced).unwrap(),
            Some(coalesced.len() - error.len())
        );
    }

    #[test]
    fn daemon_rejects_malformed_protocol_corpus_values_after_framing() {
        for fixture in [
            include_str!("../../../tests/protocol-corpus/malformed-negative-nested-length.hex"),
            include_str!("../../../tests/protocol-corpus/malformed-payload-boundary.hex"),
        ] {
            let frame = hex::decode(fixture.trim()).unwrap();
            assert_eq!(split_frame(&frame).unwrap(), Some(frame.len()));
            assert!(decode_request(&frame).is_err());
        }
    }

    #[test]
    fn decodes_independently_encoded_bser_v1_request() {
        let frame = b"\x00\x01\x05\x0d\x00\x00\x00\x00\x03\x01\x02\x03\x07get-pid";

        let (encoding, decoded) = decode_request(frame).unwrap();

        assert_eq!(encoding, Encoding::BserV1.into());
        assert_eq!(decoded, [json!("get-pid")]);
    }

    #[test]
    fn decode_request_reads_v2_capabilities_from_the_header() {
        let frame = serde_bser::serialize_with_options(
            Vec::new(),
            [json!("version")],
            serde_bser::SerializerOptions::v2(3),
        )
        .unwrap();

        let (encoding, _) = decode_request(&frame).unwrap();

        assert_eq!(encoding.format, Encoding::BserV2);
        assert_eq!(encoding.capabilities, 3);
    }

    #[test]
    fn rejects_invalid_command_shapes_with_upstream_validation_messages() {
        for (request, message) in [
            (
                &br"[]"[..],
                "invalid command (expected an array with some elements!)",
            ),
            (
                br#"[1, "version"]"#,
                "invalid command: expected element 0 to be the command name",
            ),
            (
                br#"{"not":"an array"}"#,
                "invalid command (expected an array with some elements!)",
            ),
        ] {
            let rejected = decode_request(request).unwrap_err();
            assert_eq!(
                rejected.reply.unwrap()["error"],
                format!("watchman::CommandValidationError: failed to validate command: {message}")
            );
        }
    }

    #[test]
    fn invalid_bser_command_shape_closes_without_reply() {
        let frame = serde_bser::serialize_v1(Vec::new(), json!({"command":"version"})).unwrap();

        assert!(decode_request(&frame).unwrap_err().reply.is_none());
    }

    #[test]
    fn json_request_lines_are_bounded_by_the_request_limit() {
        let mut at_limit = vec![b'x'; MAX_FRAME_BYTES - 1];
        at_limit.push(b'\n');
        assert_eq!(split_frame(&at_limit).unwrap(), Some(MAX_FRAME_BYTES));

        let mut over_limit = vec![b'x'; MAX_FRAME_BYTES];
        over_limit.push(b'\n');
        assert_eq!(
            split_frame(&over_limit).unwrap_err().to_string(),
            REQUEST_TOO_LARGE
        );

        assert_eq!(split_frame(&at_limit[..MAX_FRAME_BYTES - 1]).unwrap(), None);
        assert_eq!(
            split_frame(&over_limit[..MAX_FRAME_BYTES])
                .unwrap_err()
                .to_string(),
            REQUEST_TOO_LARGE
        );
    }

    #[test]
    fn oversized_bser_declarations_are_reported_as_a_too_large_request() {
        let mut declared_max = vec![0, 2, 0, 0, 0, 0, BSER_INT64];
        declared_max.extend_from_slice(&i64::MAX.to_le_bytes());

        assert_eq!(
            split_frame(&declared_max).unwrap_err().to_string(),
            REQUEST_TOO_LARGE
        );
        assert_ne!(
            split_frame(&[0, 2, 0, 0, 0, 0, 0xff])
                .unwrap_err()
                .to_string(),
            REQUEST_TOO_LARGE
        );
    }

    #[test]
    fn responses_are_not_limited_to_the_request_frame_size() {
        let mut bser = vec![0, 2, 0, 0, 0, 0, BSER_INT32];
        bser.extend_from_slice(
            &i32::try_from(MAX_FRAME_BYTES - 11 + 1)
                .unwrap()
                .to_le_bytes(),
        );
        bser.resize(MAX_FRAME_BYTES + 1, 0);
        assert_eq!(split_response_frame(&bser).unwrap(), Some(bser.len()));

        let mut json = vec![b'x'; MAX_FRAME_BYTES];
        json.push(b'\n');
        assert_eq!(split_response_frame(&json).unwrap(), Some(json.len()));
        assert!(split_frame(&json).is_err());
    }

    #[test]
    fn responses_with_more_items_than_a_request_may_carry_decode() {
        let files = vec![json!("a.txt"); serde_bser::frame::MAX_REQUEST_ITEMS + 1];
        let response = json!({"version": "1", "files": files});
        let frame = encode_envelope(Encoding::BserV2.into(), response).unwrap();

        let decoded = decode_envelope(&frame).unwrap();
        assert_eq!(
            decoded["files"].as_array().map(Vec::len),
            Some(serde_bser::frame::MAX_REQUEST_ITEMS + 1)
        );
        assert!(decode_request(&frame).is_err());
    }

    #[test]
    fn writes_bser_v1_responses_with_v1_header() {
        let expected = json!({"version": crate::PROTOCOL_VERSION, "pid": 1});
        let output = encode_envelope(Encoding::BserV1.into(), expected).unwrap();
        assert_eq!(&output[..3], &[0, 1, BSER_INT32]);

        let decoded: serde_bser::value::Value = serde_bser::from_slice(&output).unwrap();
        let decoded = crate::wire_value::from_bser_response(decoded, false);
        assert_eq!(decoded["pid"], json!(1));
        assert_eq!(
            crate::wire_value::as_byte_string(&decoded["version"]),
            Some(crate::PROTOCOL_VERSION.as_bytes().to_vec()),
            "BSER v1 must write strings as byte strings: {decoded:?}"
        );
    }

    #[test]
    fn writes_bser_v2_responses_with_text_for_valid_utf8_values() {
        let expected =
            json!({"version": crate::PROTOCOL_VERSION, "config": {"ignore_dirs": ["build"]}});
        let output = encode_envelope(Encoding::BserV2.into(), expected).unwrap();

        let decoded: serde_bser::value::Value = serde_bser::from_slice(&output).unwrap();
        let serde_bser::value::Value::Object(decoded) = decoded else {
            panic!("expected object response");
        };
        let serde_bser::value::Value::Object(config) = &decoded["config"] else {
            panic!("expected config object");
        };
        let serde_bser::value::Value::Array(ignore_dirs) = &config["ignore_dirs"] else {
            panic!("expected ignore_dirs array");
        };
        assert_eq!(
            ignore_dirs[0],
            serde_bser::value::Value::Utf8String("build".into())
        );
    }
}
