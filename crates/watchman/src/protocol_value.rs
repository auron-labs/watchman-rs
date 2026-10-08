/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Byte-string carriage through the JSON-shaped protocol value flow.
//!
//! Daemon requests and responses are handled as [`serde_json::Value`], which
//! cannot hold a Unix path that is not valid UTF-8. BSER can, as a
//! `BSER_BYTESTRING`. To keep those bytes lossless we tag them with a
//! single-key object (`{"$bytes": [..]}`): the tag is valid, unambiguous JSON
//! and is turned back into a real BSER byte string by [`ByteAware`] when an
//! envelope is written for a BSER client.
//!
//! A decoded BSER `ByteString` is tagged even when its bytes are valid UTF-8,
//! so re-emission keeps the byte-string opcode rather than collapsing to a
//! `Utf8String`. Daemon-built path values still render valid UTF-8 as ordinary
//! text (so BSER v2 capability negotiation is unchanged) because their type is
//! chosen at construction, not decoded.
//!
//! Because JSON text can spell that tag too, a client object whose key would
//! collide is marked with [`escape_reserved_keys`] while the daemon holds it and
//! restored with [`restore_reserved_keys`] before it is rendered. That keeps an
//! ordinary object from ever being re-encoded as a byte string while still
//! letting `byte_string_value` own the real byte-string representation.

use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{Map, Value};

/// Reserved key that marks a byte array inside a protocol value.
pub const BYTE_STRING_KEY: &str = "$bytes";

/// Internal marker prefixed to an ordinary client key that would otherwise be
/// mistaken for a tagged byte string. It is stripped again by
/// [`restore_reserved_keys`] (or by the byte-aware serializer) before the value
/// reaches any client, so the client still sees its original `$bytes` key.
const RESERVED_KEY_MARK: &str = "\u{0}";

fn escape_reserved_key(key: &str) -> String {
    // Injective: a key that already uses the marker gets a second marker so it
    // can never collide with the escaped form of `$bytes`.
    if key == BYTE_STRING_KEY || key.starts_with(RESERVED_KEY_MARK) {
        format!("{RESERVED_KEY_MARK}{key}")
    } else {
        key.to_string()
    }
}

fn restore_reserved_key(key: &str) -> &str {
    key.strip_prefix(RESERVED_KEY_MARK).unwrap_or(key)
}

/// Marks ordinary client objects whose key would otherwise look like a tagged
/// byte string, so they are never re-encoded as BSER byte strings.
///
/// The marker is an injective prefix code: a key equal to [`BYTE_STRING_KEY`]
/// or already starting with the marker gets one more marker. [`restore_reserved_keys`]
/// strips exactly one, so any client key round-trips unchanged. Both
/// [`from_bser_value`]/[`from_bser_response`] and JSON request decoding apply
/// this to object keys before the value enters the protocol flow.
pub fn escape_reserved_keys(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(escape_reserved_keys),
        Value::Object(map) => {
            for item in map.values_mut() {
                escape_reserved_keys(item);
            }
            if !map
                .keys()
                .any(|key| key == BYTE_STRING_KEY || key.starts_with(RESERVED_KEY_MARK))
            {
                return;
            }
            let entries = std::mem::take(map);
            for (key, item) in entries {
                map.insert(escape_reserved_key(&key), item);
            }
        }
        _ => {}
    }
}

/// Reverses [`escape_reserved_keys`] so a client still observes its own object.
pub fn restore_reserved_keys(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(restore_reserved_keys),
        Value::Object(map) => {
            for item in map.values_mut() {
                restore_reserved_keys(item);
            }
            if !map.keys().any(|key| key.starts_with(RESERVED_KEY_MARK)) {
                return;
            }
            let entries = std::mem::take(map);
            for (key, item) in entries {
                map.insert(restore_reserved_key(&key).to_string(), item);
            }
        }
        _ => {}
    }
}

/// Converts a decoded BSER request value into the JSON-shaped protocol value
/// flow.
///
/// Every BSER `ByteString`, valid UTF-8 included, becomes a tagged byte string
/// so a later re-emission keeps the byte-string opcode. An ordinary object whose
/// key would look like that tag is escaped so it stays an object.
pub fn from_bser_value(value: serde_bser::value::Value) -> Value {
    convert_bser_value(value, true, false)
}

/// Converts a decoded BSER response value into the JSON-shaped value flow.
///
/// Object keys are escaped exactly as for a request so an ordinary object whose
/// key looks like the byte-string tag stays an object, and a genuine
/// `ByteString` keeps its tag. `collapse_valid_utf8` is only for encodings that
/// cannot express text separately (BSER v1, or v2 with Unicode disabled): there
/// a byte string that spells valid UTF-8 is projected to text for display,
/// while bytes that cannot be UTF-8 keep the explicit tag.
pub fn from_bser_response(value: serde_bser::value::Value, collapse_valid_utf8: bool) -> Value {
    convert_bser_value(value, true, collapse_valid_utf8)
}

fn convert_bser_value(
    value: serde_bser::value::Value,
    escape_keys: bool,
    collapse_valid_utf8: bool,
) -> Value {
    match value {
        serde_bser::value::Value::Array(values) => Value::Array(
            values
                .into_iter()
                .map(|value| convert_bser_value(value, escape_keys, collapse_valid_utf8))
                .collect(),
        ),
        serde_bser::value::Value::Object(entries) => Value::Object(
            entries
                .into_iter()
                .map(|(key, value)| {
                    let key = if escape_keys {
                        escape_reserved_key(&key)
                    } else {
                        key
                    };
                    (
                        key,
                        convert_bser_value(value, escape_keys, collapse_valid_utf8),
                    )
                })
                .collect(),
        ),
        serde_bser::value::Value::ByteString(bytes) => {
            if collapse_valid_utf8 {
                match bytes.try_into() {
                    Ok(text) => Value::String(text),
                    Err(err) => byte_string_value(err.into_bytes()),
                }
            } else {
                byte_string_value(bytes.into_bytes())
            }
        }
        serde_bser::value::Value::Integer(number) => Value::Number(number.into()),
        serde_bser::value::Value::Real(number) => serde_json::Number::from_f64(number)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        serde_bser::value::Value::Bool(value) => Value::Bool(value),
        serde_bser::value::Value::Null => Value::Null,
        serde_bser::value::Value::Utf8String(text) => Value::String(text),
    }
}

/// Render raw bytes as an explicit protocol value.
pub fn byte_string_value(bytes: impl Into<Vec<u8>>) -> Value {
    let mut object = Map::new();
    object.insert(
        BYTE_STRING_KEY.to_string(),
        Value::Array(bytes.into().into_iter().map(Value::from).collect()),
    );
    Value::Object(object)
}

/// Recover the raw bytes from a value produced by [`byte_string_value`].
///
/// The tag is reserved for genuine byte strings; ordinary client objects that
/// happen to use the same key are marked by [`escape_reserved_keys`] before
/// they enter the protocol flow, so they never match here.
pub fn as_byte_string(value: &Value) -> Option<Vec<u8>> {
    let Value::Object(object) = value else {
        return None;
    };
    if object.len() != 1 {
        return None;
    }
    let entries = object.get(BYTE_STRING_KEY)?.as_array()?;
    let mut bytes = Vec::with_capacity(entries.len());
    for entry in entries {
        bytes.push(u8::try_from(entry.as_u64()?).ok()?);
    }
    Some(bytes)
}

/// Reads a protocol value as request text: an ordinary JSON string, or a tagged
/// byte string that is valid UTF-8. BSER v1 encodes every string as a byte
/// string, so structural request text (commands, field names, paths) must be
/// read this way.
pub fn as_text(value: &Value) -> Option<String> {
    if let Some(text) = value.as_str() {
        return Some(text.to_string());
    }
    String::from_utf8(as_byte_string(value)?).ok()
}

/// Restores ordinary strings for structural request parsing while keeping
/// opaque `metadata` values tagged, so a value the daemon echoes still carries
/// its BSER byte-string provenance.
pub fn normalize_request_text(value: &mut Value) {
    if matches!(value, Value::Object(_)) {
        if let Some(bytes) = as_byte_string(value) {
            if let Ok(text) = String::from_utf8(bytes) {
                *value = Value::String(text);
            }
            return;
        }
    }
    match value {
        Value::Array(items) => items.iter_mut().for_each(normalize_request_text),
        Value::Object(map) => {
            for (key, item) in map.iter_mut() {
                if key != "metadata" {
                    normalize_request_text(item);
                }
            }
        }
        _ => {}
    }
}

/// Extracts a filesystem path from a protocol value. Valid UTF-8 strings are
/// ordinary text; a tagged byte string (see [`byte_string_value`]) carries raw
/// Unix path bytes losslessly.
pub fn path_from_value(value: &Value) -> Option<PathBuf> {
    if let Some(text) = value.as_str() {
        return Some(PathBuf::from(text));
    }
    path_from_bytes(as_byte_string(value)?)
}

#[cfg(unix)]
pub fn path_from_bytes(bytes: Vec<u8>) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;

    Some(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
}

#[cfg(not(unix))]
pub fn path_from_bytes(bytes: Vec<u8>) -> Option<PathBuf> {
    String::from_utf8(bytes).ok().map(PathBuf::from)
}

/// Render a filesystem path as a protocol value. On Unix the bytes are
/// preserved exactly while valid UTF-8 keeps the ordinary string form so BSER
/// v2 capability negotiation still applies. Windows paths are Unicode and keep
/// their existing lossy rendering.
#[cfg(unix)]
pub fn path_value(path: &Path) -> Value {
    use std::os::unix::ffi::OsStrExt;

    match path.to_str() {
        Some(text) => Value::String(text.to_string()),
        None => byte_string_value(path.as_os_str().as_bytes().to_vec()),
    }
}

#[cfg(not(unix))]
pub fn path_value(path: &Path) -> Value {
    // Root-relative paths live in Watchman's '/'-delimited logical namespace;
    // absolute host paths keep their native rendering.
    if path.is_absolute() {
        Value::String(path.to_string_lossy().into_owned())
    } else {
        Value::String(path.to_string_lossy().replace('\\', "/"))
    }
}

/// Serializes a protocol value, emitting tagged byte strings as BSER byte
/// strings rather than as their JSON tag object.
pub struct ByteAware<'a>(pub &'a Value);

impl Serialize for ByteAware<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serialize_value(self.0, serializer, false)
    }
}

/// Serializes a protocol value for a CLI BSER conversion, where Watchman's
/// client renderer writes ordinary text as BSER byte strings.
pub struct ByteStringAware<'a>(pub &'a Value);

impl Serialize for ByteStringAware<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serialize_value(self.0, serializer, true)
    }
}

/// Serializes a top-level array of protocol values with the same byte-string
/// conversion as [`ByteAware`]. Requests are carried as a bare array rather
/// than a [`Value::Array`].
pub struct ByteAwareArray<'a>(pub &'a [Value]);

impl Serialize for ByteAwareArray<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeSeq;

        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for item in self.0 {
            seq.serialize_element(&ByteAware(item))?;
        }
        seq.end()
    }
}

fn serialize_value<S>(
    value: &Value,
    serializer: S,
    strings_as_bytes: bool,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    match value {
        Value::Array(items) => {
            use serde::ser::SerializeSeq;

            let mut seq = serializer.serialize_seq(Some(items.len()))?;
            for item in items {
                seq.serialize_element(&ByteStringMode(item, strings_as_bytes))?;
            }
            seq.end()
        }
        Value::Object(object) => {
            if let Some(bytes) = as_byte_string(value) {
                return serializer.serialize_bytes(&bytes);
            }
            use serde::ser::SerializeMap;

            let mut map = serializer.serialize_map(Some(object.len()))?;
            for (key, item) in object {
                map.serialize_entry(
                    restore_reserved_key(key),
                    &ByteStringMode(item, strings_as_bytes),
                )?;
            }
            map.end()
        }
        Value::String(text) if strings_as_bytes => serializer.serialize_bytes(text.as_bytes()),
        other => other.serialize(serializer),
    }
}

struct ByteStringMode<'a>(&'a Value, bool);

impl Serialize for ByteStringMode<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serialize_value(self.0, serializer, self.1)
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::path_value;
    use super::{
        ByteAware, ByteStringAware, as_byte_string, byte_string_value, escape_reserved_keys,
        from_bser_response, from_bser_value, normalize_request_text, path_from_value,
        restore_reserved_keys,
    };
    use serde_json::json;
    #[cfg(unix)]
    use std::path::Path;

    #[test]
    fn byte_strings_round_trip_and_do_not_alias_literal_text() {
        let raw = byte_string_value(vec![0xff, 0xfe]);
        assert_eq!(as_byte_string(&raw), Some(vec![0xff, 0xfe]));
        assert_eq!(as_byte_string(&json!("\\xff")), None);
        assert_ne!(raw, json!("\\xff"));
    }

    #[test]
    fn tagged_byte_strings_keep_the_byte_string_opcode_for_valid_and_invalid_bytes() {
        // Provenance is the tag, not the byte values: a byte string stays a
        // byte string even when its bytes happen to spell valid UTF-8.
        for bytes in [b"hello".to_vec(), vec![0xff, 0x00]] {
            let value = json!({"name": byte_string_value(bytes.clone())});
            let frame = serde_bser::serialize_v1(Vec::new(), ByteAware(&value)).unwrap();
            let decoded: serde_bser::value::Value = serde_bser::from_slice(&frame).unwrap();
            let serde_bser::value::Value::Object(entries) = decoded else {
                panic!("expected object");
            };
            assert_eq!(
                entries.get("name").cloned(),
                Some(serde_bser::value::Value::ByteString(bytes.into())),
                "tagged byte strings must keep the byte-string opcode"
            );
        }
        assert_ne!(byte_string_value(b"hello".to_vec()), json!("hello"));
    }

    #[test]
    fn cli_bser_conversion_writes_plain_text_as_byte_strings() {
        let frame = serde_bser::ser::serialize(
            Vec::new(),
            ByteStringAware(&json!({"version": "4.9.0", "sockname": "/tmp/watchman.sock"})),
        )
        .unwrap();
        let serde_bser::value::Value::Object(response) =
            serde_bser::from_slice::<serde_bser::value::Value>(&frame).unwrap()
        else {
            panic!("expected object");
        };

        for field in ["version", "sockname"] {
            assert!(
                matches!(
                    response.get(field),
                    Some(serde_bser::value::Value::ByteString(_))
                ),
                "{field} must be a BSER byte string: {response:?}"
            );
        }
    }

    #[test]
    fn escaped_client_objects_are_not_confused_with_tagged_byte_strings() {
        // A client object shaped like the internal tag is escaped before
        // serialization, so the daemon's own tag remains unambiguous.
        let mut ordinary = json!({"$bytes": [255]});
        escape_reserved_keys(&mut ordinary);
        let value = json!({"name": byte_string_value(vec![255]), "metadata": ordinary});
        let frame = serde_bser::serialize_v1(Vec::new(), ByteAware(&value)).unwrap();
        let decoded: serde_bser::value::Value = serde_bser::from_slice(&frame).unwrap();
        let serde_bser::value::Value::Object(entries) = decoded else {
            panic!("expected object");
        };
        assert_eq!(
            entries.get("name").cloned(),
            Some(serde_bser::value::Value::ByteString(vec![255].into())),
            "the daemon's own byte string must keep the byte-string opcode"
        );
        let serde_bser::value::Value::Object(metadata) = entries.get("metadata").unwrap() else {
            panic!("ordinary client object must stay an object: {entries:?}");
        };
        assert_eq!(
            metadata.get("$bytes").cloned(),
            Some(serde_bser::value::Value::Array(vec![
                serde_bser::value::Value::Integer(255)
            ])),
            "the client's own key must survive the escape round-trip"
        );
    }

    #[test]
    fn reserved_key_escape_is_injective_for_adversarial_keys() {
        let cases = [
            json!({"$bytes": [255]}),
            json!({"\u{0}$bytes": [255]}),
            json!({"\u{0}\u{0}$bytes": [255]}),
            json!({"$bytes": [1], "\u{0}$bytes": [2], "plain": [3]}),
            json!({"nested": {"$bytes": [104, 105]}, "\u{0}": {"$bytes": [4]}}),
        ];
        let mut escaped = Vec::new();
        for original in &cases {
            let mut value = original.clone();
            escape_reserved_keys(&mut value);
            assert_ne!(
                &value, original,
                "reserved keys should be marked internally"
            );
            escaped.push(value);
        }
        for (i, left) in escaped.iter().enumerate() {
            for (j, right) in escaped.iter().enumerate() {
                if i != j {
                    assert_ne!(left, right, "distinct client objects must not collide");
                }
            }
        }
        for (original, mut value) in cases.into_iter().zip(escaped) {
            restore_reserved_keys(&mut value);
            assert_eq!(
                value, original,
                "rendering must restore the client's object exactly"
            );
        }
    }

    #[test]
    fn bser_objects_and_byte_strings_stay_distinct_after_conversion() {
        use serde_bser::value::Value as BserValue;

        let object = BserValue::Object(std::collections::HashMap::from([(
            "$bytes".to_string(),
            BserValue::Array(vec![BserValue::Integer(255)]),
        )]));
        let converted = from_bser_value(object);
        assert!(
            matches!(&converted, serde_json::Value::Object(map) if map.contains_key("\u{0}$bytes")),
            "a BSER object shaped like the tag must be escaped, not tagged: {converted:?}"
        );
        let frame = serde_bser::serialize_v1(Vec::new(), ByteAware(&converted)).unwrap();
        let decoded: serde_bser::value::Value = serde_bser::from_slice(&frame).unwrap();
        let serde_bser::value::Value::Object(entries) = decoded else {
            panic!("expected object");
        };
        assert!(entries.contains_key("$bytes"));

        for bytes in [b"hello".to_vec(), vec![0xff]] {
            let converted = from_bser_value(BserValue::ByteString(bytes.clone().into()));
            assert_eq!(as_byte_string(&converted), Some(bytes));
        }
        // A UTF-8 string opcode stays ordinary text.
        assert_eq!(
            from_bser_value(BserValue::Utf8String("hello".to_string())),
            json!("hello")
        );
    }

    #[test]
    fn bser_response_conversion_preserves_bytes_when_the_encoding_has_text() {
        use serde_bser::value::Value as BserValue;

        let response = || {
            BserValue::Object(std::collections::HashMap::from([
                ("$bytes".to_string(), BserValue::Integer(1)),
                (
                    "text".to_string(),
                    BserValue::ByteString(b"hi".to_vec().into()),
                ),
                ("raw".to_string(), BserValue::ByteString(vec![0xff].into())),
            ]))
        };

        // BSER v2 with Unicode: a `ByteString` is real data even when its bytes
        // are valid UTF-8, so it keeps its tag; only the object key is escaped.
        let serde_json::Value::Object(map) = from_bser_response(response(), false) else {
            panic!("expected object");
        };
        assert!(
            map.contains_key("\u{0}$bytes"),
            "object keys are escaped, not tagged: {map:?}"
        );
        assert_eq!(
            map.get("text").cloned(),
            Some(byte_string_value(b"hi".to_vec()))
        );
        assert_eq!(map.get("raw").cloned(), Some(byte_string_value(vec![0xff])));

        // BSER v1 / Unicode disabled: byte strings are the only string type, so
        // valid UTF-8 is projected to text while non-UTF-8 keeps the tag.
        let serde_json::Value::Object(map) = from_bser_response(response(), true) else {
            panic!("expected object");
        };
        assert_eq!(map.get("text").cloned(), Some(json!("hi")));
        assert_eq!(map.get("raw").cloned(), Some(byte_string_value(vec![0xff])));
    }

    #[test]
    fn normalize_request_text_keeps_metadata_byte_strings_tagged() {
        let mut request = json!([
            byte_string_value(b"subscribe".to_vec()),
            byte_string_value(b"/repo".to_vec()),
            {
                "name": byte_string_value(b"busy".to_vec()),
                "metadata": byte_string_value(b"raw\xff".to_vec()),
            }
        ]);
        normalize_request_text(&mut request);
        assert_eq!(request[0], json!("subscribe"));
        assert_eq!(request[1], json!("/repo"));
        assert_eq!(request[2]["name"], json!("busy"));
        assert_eq!(
            request[2]["metadata"],
            byte_string_value(b"raw\xff".to_vec()),
            "opaque metadata must keep its byte-string tag"
        );
    }

    #[test]
    fn path_from_value_accepts_text_and_tagged_bytes_and_rejects_objects() {
        assert_eq!(
            path_from_value(&json!("dir/file")),
            Some(std::path::PathBuf::from("dir/file"))
        );
        assert!(path_from_value(&json!({"$bytes": [1, 2]})).is_some());
        assert_eq!(path_from_value(&json!({})), None);
    }

    #[cfg(unix)]
    #[test]
    fn path_from_value_preserves_invalid_bytes() {
        use std::os::unix::ffi::OsStrExt;

        let value = json!({"$bytes": [98, 97, 100, 255]});
        let path = path_from_value(&value).expect("tagged bytes should decode");
        assert_eq!(path.as_os_str().as_bytes(), b"bad\xff");
    }

    #[test]
    fn tagged_byte_strings_serialize_as_bser_byte_strings() {
        let frame =
            serde_bser::serialize_v1(Vec::new(), ByteAware(&json!({"name": {"$bytes": [0xff]}})))
                .unwrap();
        let decoded: serde_bser::value::Value = serde_bser::from_slice(&frame).unwrap();
        let serde_bser::value::Value::Object(entries) = decoded else {
            panic!("expected object");
        };
        assert_eq!(
            entries.get("name"),
            Some(&serde_bser::value::Value::ByteString(vec![0xff].into()))
        );
    }

    #[cfg(unix)]
    #[test]
    fn path_value_preserves_invalid_utf8_bytes_and_literal_backslashes() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let invalid = path_value(Path::new(OsStr::from_bytes(b"bad\xff")));
        assert_eq!(as_byte_string(&invalid), Some(b"bad\xff".to_vec()));
        assert_eq!(
            path_value(Path::new("bad\\xff")),
            serde_json::Value::String("bad\\xff".to_string())
        );
    }
}
