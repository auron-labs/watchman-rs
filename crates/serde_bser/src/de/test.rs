/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::Cursor;

use serde::Deserialize;

use crate::Error;
use crate::de::Deserializer;
use crate::de::SliceRead;
use crate::from_reader;
use crate::from_slice;
use crate::header::BSER_ARRAY;
use crate::header::BSER_BYTESTRING;
use crate::header::BSER_INT32;
use crate::header::BSER_OBJECT;
use crate::header::BSER_SKIP;
use crate::header::BSER_TEMPLATE;
use crate::header::encode_int;
use crate::value::Value;

const BASIC_V1_SERIALIZED: &[u8] = b"\x00\x01\x053\x00\x00\x00\x01\x03\x03\r\x03\x04name\
                                  \r\x03\x08watchman\r\x03\x06values\x00\x03\x03\x03\x07\
                                  \x03*\x04\x00\x04\r\x03\x07enabled\x08";

/// Borrowed from the input for `from_slice`, owned for `from_reader`.
#[derive(Debug, Deserialize, Eq, Hash, PartialEq)]
struct Bytestring<'a>(#[serde(borrow)] Cow<'a, [u8]>);

impl<'a> From<&'a [u8]> for Bytestring<'a> {
    fn from(value: &'a [u8]) -> Self {
        Bytestring(Cow::Borrowed(value))
    }
}

impl<'b> PartialEq<&'b [u8]> for Bytestring<'_> {
    fn eq(&self, rhs: &&'b [u8]) -> bool {
        self.0 == *rhs
    }
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
struct BytestringArray<'a>(#[serde(borrow)] Vec<Bytestring<'a>>);

#[derive(Debug, Deserialize, Eq, PartialEq)]
struct BytestringObject<'a>(#[serde(borrow)] HashMap<Bytestring<'a>, Bytestring<'a>>);

#[derive(Debug, Deserialize, Eq, PartialEq)]
struct TwoBytestrings<'a>(
    #[serde(borrow)] Bytestring<'a>,
    #[serde(borrow)] Bytestring<'a>,
);

#[derive(Debug, Deserialize, Eq, PartialEq)]
#[expect(clippy::enum_variant_names)]
enum BytestringVariant<'a> {
    TestUnit,
    TestNewtype(Bytestring<'a>),
    TestTuple(
        #[serde(borrow)] Bytestring<'a>,
        #[serde(borrow)] Bytestring<'a>,
    ),
    TestStruct {
        #[serde(borrow)]
        abc: Bytestring<'a>,
        #[serde(borrow)]
        def: Bytestring<'a>,
    },
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
#[expect(clippy::enum_variant_names)]
enum StringVariant {
    TestUnit,
    TestNewtype(String),
    TestTuple(String, String),
    TestStruct { abc: String, def: String },
}

#[test]
fn v1_frame_decodes_through_public_api() {
    #[derive(Debug, Deserialize, Eq, PartialEq)]
    struct V1Fixture {
        name: String,
        values: Vec<i64>,
        enabled: bool,
    }

    let expected = V1Fixture {
        name: "watchman".into(),
        values: vec![7, 42, 1024],
        enabled: true,
    };
    assert_eq!(
        from_slice::<V1Fixture>(BASIC_V1_SERIALIZED).unwrap(),
        expected
    );
    assert_eq!(
        from_reader::<_, V1Fixture>(Cursor::new(BASIC_V1_SERIALIZED)).unwrap(),
        expected
    );
}

#[test]
fn public_decoder_accepts_v1_and_exposes_wire_metadata() {
    let v1 = b"\x00\x01\x05\x0d\x00\x00\x00\x00\x03\x01\x02\x03\x07get-pid";
    let decoded: Vec<String> = from_slice(v1).unwrap();
    assert_eq!(decoded, vec!["get-pid"]);

    let mut deserializer = Deserializer::new(SliceRead::new(v1)).unwrap();
    let _: Vec<String> = Deserialize::deserialize(&mut deserializer).unwrap();
    assert_eq!(deserializer.version(), 1);
    assert_eq!(deserializer.capabilities(), 0);
    deserializer.end().unwrap();

    let v2 = b"\x00\x02\x03\x00\x00\x00\x03\x01\x08";
    let deserializer = Deserializer::new(SliceRead::new(v2)).unwrap();
    assert_eq!(deserializer.version(), 2);
    assert_eq!(deserializer.capabilities(), 3);
}

#[test]
fn public_decoder_rejects_unsupported_wire_versions() {
    let error = from_slice::<Vec<String>>(b"\x00\x03\x05\x01\x00\x00\x00\x0a").unwrap_err();

    assert!(matches!(
        error,
        Error::DeInvalidMagic { magic } if magic == vec![0, 3]
    ));
}

#[test]
fn test_basic_array_and_tuple() {
    let bser_v2 =
        b"\x00\x02\x00\x00\x00\x00\x05\x11\x00\x00\x00\x00\x03\x02\x02\x03\x03Tom\x02\x03\x05Jerry";
    let decoded = from_slice::<BytestringArray<'_>>(bser_v2).unwrap();
    assert_eq!(decoded.0, vec![&b"Tom"[..], &b"Jerry"[..]]);

    let decoded = from_slice::<TwoBytestrings<'_>>(bser_v2).unwrap();
    assert_eq!(decoded.0, &b"Tom"[..]);
    assert_eq!(decoded.1, &b"Jerry"[..]);

    let decoded: Vec<String> = from_reader(Cursor::new(bser_v2)).unwrap();
    assert_eq!(decoded, vec!["Tom", "Jerry"]);

    let decoded: (String, String) = from_reader(Cursor::new(bser_v2)).unwrap();
    assert_eq!(decoded, ("Tom".to_string(), "Jerry".to_string()));
}

#[test]
fn test_basic_object() {
    let bser_v2 =
        b"\x00\x02\x00\x00\x00\x00\x05\x0f\x00\x00\x00\x01\x03\x01\x02\x03\x03abc\x02\x03\x03def";
    let decoded = from_slice::<BytestringObject<'_>>(bser_v2).unwrap();
    let expected = HashMap::from([(Bytestring::from(&b"abc"[..]), Bytestring::from(&b"def"[..]))]);
    assert_eq!(decoded.0, expected);

    let decoded: HashMap<String, String> = from_reader(Cursor::new(bser_v2)).unwrap();
    assert_eq!(
        decoded,
        HashMap::from([("abc".to_string(), "def".to_string())])
    );
}

#[test]
fn test_bare_variant() {
    // "TestUnit"
    let bser_v2 = b"\x00\x02\x00\x00\x00\x00\x05\x0b\x00\x00\x00\x02\x03\x08TestUnit";
    let decoded = from_slice::<BytestringVariant<'_>>(bser_v2).unwrap();
    assert_eq!(decoded, BytestringVariant::TestUnit);

    let decoded: StringVariant = from_reader(Cursor::new(bser_v2)).unwrap();
    assert_eq!(decoded, StringVariant::TestUnit);
}

#[test]
fn test_unit_variant() {
    // {"TestUnit": null}
    let bser_v2 = b"\x00\x02\x00\x00\x00\x00\x05\x0f\x00\x00\x00\x01\x03\x01\x02\x03\x08TestUnit\n";
    let decoded = from_slice::<BytestringVariant<'_>>(bser_v2).unwrap();
    assert_eq!(decoded, BytestringVariant::TestUnit);

    let decoded: StringVariant = from_reader(Cursor::new(bser_v2)).unwrap();
    assert_eq!(decoded, StringVariant::TestUnit);
}

#[test]
fn test_newtype_variant() {
    // {"TestNewtype": "foobar"}
    let bser_v2 =
        b"\x00\x02\x00\x00\x00\x00\x05\x1a\x00\x00\x00\x01\x03\x01\x02\x03\x0bTestNewtype\
                    \x02\x03\x06foobar";
    let decoded = from_slice::<BytestringVariant<'_>>(bser_v2).unwrap();
    assert_eq!(
        decoded,
        BytestringVariant::TestNewtype((&b"foobar"[..]).into())
    );

    let decoded: StringVariant = from_reader(Cursor::new(bser_v2)).unwrap();
    assert_eq!(decoded, StringVariant::TestNewtype("foobar".into()));
}

#[test]
fn test_tuple_variant() {
    // {"TestTuple": ["foo", "bar"]}
    let bser_v2 = b"\x00\x02\x00\x00\x00\x00\x05\x1e\x00\x00\x00\x01\x03\x01\x02\x03\tTestTuple\
                    \x00\x03\x02\x02\x03\x03foo\x02\x03\x03bar";
    let decoded = from_slice::<BytestringVariant<'_>>(bser_v2).unwrap();
    assert_eq!(
        decoded,
        BytestringVariant::TestTuple((&b"foo"[..]).into(), (&b"bar"[..]).into())
    );

    let decoded: StringVariant = from_reader(Cursor::new(bser_v2)).unwrap();
    assert_eq!(
        decoded,
        StringVariant::TestTuple("foo".into(), "bar".into())
    );
}

#[test]
fn test_struct_variant() {
    // {"TestStruct": {"abc": "foo", "def": "bar"}}
    let bser_v2 = b"\x00\x02\x00\x00\x00\x00\x05+\x00\x00\x00\x01\x03\x01\x02\x03\nTestStruct\
                    \x01\x03\x02\x02\x03\x03abc\x02\x03\x03foo\x02\x03\x03def\x02\x03\x03bar";
    let decoded = from_slice::<BytestringVariant<'_>>(bser_v2).unwrap();
    assert_eq!(
        decoded,
        BytestringVariant::TestStruct {
            abc: (&b"foo"[..]).into(),
            def: (&b"bar"[..]).into(),
        }
    );

    let decoded: StringVariant = from_reader(Cursor::new(bser_v2)).unwrap();
    assert_eq!(
        decoded,
        StringVariant::TestStruct {
            abc: "foo".into(),
            def: "bar".into(),
        }
    );
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
struct BytestringTemplateObject<'a> {
    abc: i32,
    #[serde(borrow)]
    def: Option<Bytestring<'a>>,
    ghi: Option<i64>,
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
struct TemplateObject {
    abc: i32,
    def: Option<String>,
    ghi: Option<i64>,
}

#[test]
fn test_template() {
    // Logical expansion of this template:
    // [
    //   {"abc": 123, "def": "bar", "ghi": null},
    //   {"abc": 456,               "ghi": 789},
    // ]
    //
    // The second "def" is skipped.
    let bser_v2 = b"\x00\x02\x00\x00\x00\x00\x05(\x00\x00\x00\x0b\x00\x03\x03\x02\x03\x03abc\x02\
                    \x03\x03def\x02\x03\x03ghi\x03\x02\x03{\x02\x03\x03bar\n\x04\xc8\x01\x0c\x04\
                    \x15\x03";
    let decoded = from_slice::<Vec<BytestringTemplateObject<'_>>>(bser_v2).unwrap();
    assert_eq!(
        decoded,
        vec![
            BytestringTemplateObject {
                abc: 123,
                def: Some((&b"bar"[..]).into()),
                ghi: None,
            },
            BytestringTemplateObject {
                abc: 456,
                def: None,
                ghi: Some(789),
            },
        ]
    );

    let decoded: Vec<TemplateObject> = from_reader(Cursor::new(bser_v2)).unwrap();
    assert_eq!(
        decoded,
        vec![
            TemplateObject {
                abc: 123,
                def: Some("bar".into()),
                ghi: None,
            },
            TemplateObject {
                abc: 456,
                def: None,
                ghi: Some(789),
            },
        ]
    );
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum RequestResult<T, E> {
    Error(E),
    Ok(T),
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct FileInfo {
    name: String,
    size: u32,
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct Files {
    files: Vec<FileInfo>,
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct RequestError {
    error: String,
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct BytestringFileInfo<'a> {
    #[serde(borrow)]
    name: Bytestring<'a>,
    size: u32,
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct BytestringFiles<'a> {
    #[serde(borrow)]
    files: Vec<BytestringFileInfo<'a>>,
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct BytestringRequestError<'a> {
    #[serde(borrow)]
    error: Bytestring<'a>,
}

/// A files response in the compact (template) encoding:
/// `{"files": [{"name": ".../debug", "size": 384}, {"name": ".../deps", "size": 3200}], ...}`
const COMPACT_FILES: &[u8] = b"\x00\x02\x00\x00\x00\x00\x04\xeb\x00\x01\x03\x04\x02\x03\x05files\x0b\x00\x03\x02\x0d\x03\x04name\x0d\x03\x04size\x03\x02\x02\x038fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug\x04\x80\x01\x02\x03\x3dfbcode/scm/hg/lib/hg_watchman_client/tester/target/debug/deps\x04\x80\x0c\x02\x03\x05clock\x0d\x03\x19c\x3a1525428959\x3a45796\x3a2\x3a7717\x02\x03\x11is_fresh_instance\x09\x02\x03\x07version\x0d\x03\x054.9.1";

const COMPACT_FILES_EXPECTED: &[(&str, u32)] = &[
    (
        "fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug",
        384,
    ),
    (
        "fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug/deps",
        3200,
    ),
];

/// The same kind of response with every file spelled out as an object.
const ARRAY_FILES: &[u8] = b"\x00\x02\x00\x00\x00\x00\x04\xea\x00\x01\x03\x04\x02\x03\x07version\x02\x03\x054.9.1\x02\x03\x11is_fresh_instance\x09\x02\x03\x05clock\x02\x03\x19c\x3a1525428959\x3a45796\x3a2\x3a9642\x02\x03\x05files\x00\x03\x02\x01\x03\x02\x02\x03\x04size\x04\x80\x01\x02\x03\x04name\x02\x038fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug\x01\x03\x02\x02\x03\x04size\x04\xe0\x00\x02\x03\x04name\x02\x03\x2bfbcode/scm/hg/lib/hg_watchman_client/tester";

const ARRAY_FILES_EXPECTED: &[(&str, u32)] = &[
    (
        "fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug",
        384,
    ),
    ("fbcode/scm/hg/lib/hg_watchman_client/tester", 224),
];

/// Decode `frame` borrowed (`from_slice`) and owned (`from_reader`), both
/// directly and through an untagged enum, and compare with `expected`.
fn assert_files_decode(frame: &[u8], expected: &[(&str, u32)]) {
    let borrowed = || BytestringFiles {
        files: expected
            .iter()
            .map(|&(name, size)| BytestringFileInfo {
                name: name.as_bytes().into(),
                size,
            })
            .collect(),
    };
    let owned = || Files {
        files: expected
            .iter()
            .map(|&(name, size)| FileInfo {
                name: name.into(),
                size,
            })
            .collect(),
    };

    assert_eq!(
        from_slice::<BytestringFiles<'_>>(frame).unwrap(),
        borrowed()
    );
    assert_eq!(
        from_slice::<RequestResult<BytestringFiles<'_>, BytestringRequestError<'_>>>(frame)
            .unwrap(),
        RequestResult::Ok(borrowed())
    );
    assert_eq!(
        from_reader::<_, Files>(Cursor::new(frame)).unwrap(),
        owned()
    );
    assert_eq!(
        from_reader::<_, RequestResult<Files, RequestError>>(Cursor::new(frame)).unwrap(),
        RequestResult::Ok(owned())
    );
}

#[test]
fn test_compact_arrays() {
    assert_files_decode(COMPACT_FILES, COMPACT_FILES_EXPECTED);
}

#[test]
fn test_arrays() {
    assert_files_decode(ARRAY_FILES, ARRAY_FILES_EXPECTED);
}

fn v2_frame(payload: &[u8]) -> Vec<u8> {
    let mut frame = vec![0, 2, 0, 0, 0, 0];
    encode_int(&mut frame, i64::try_from(payload.len()).unwrap());
    frame.extend_from_slice(payload);
    frame
}

#[test]
fn malformed_lengths_and_payload_boundaries_return_errors() {
    // Negative container and string lengths.
    for payload in [
        [BSER_ARRAY, 0x03, 0xff],
        [BSER_OBJECT, 0x03, 0xff],
        [BSER_BYTESTRING, 0x03, 0xff],
    ] {
        assert!(
            matches!(
                from_slice::<Value>(&v2_frame(&payload)),
                Err(Error::DeInvalidLength { length: -1, .. })
            ),
            "negative length accepted: {payload:?}"
        );
    }

    // Lengths larger than the limits or than the bytes that follow.
    let huge = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f];
    for opcode in [BSER_ARRAY, BSER_BYTESTRING] {
        let mut payload = vec![opcode, 0x06];
        payload.extend_from_slice(&huge);
        assert!(
            matches!(
                from_slice::<Value>(&v2_frame(&payload)),
                Err(Error::DeLengthTooLarge { .. })
            ),
            "oversized length accepted: {payload:?}"
        );
    }
    assert!(matches!(
        from_slice::<Value>(&v2_frame(&[BSER_BYTESTRING, 0x03, 0x03, b'x'])),
        Err(Error::DeEof { .. })
    ));

    // PDU length larger than the frame limit, and a PDU whose payload is missing.
    let mut oversized_pdu = vec![0, 2, 0, 0, 0, 0, crate::header::BSER_INT64];
    oversized_pdu.extend_from_slice(&i64::MAX.to_le_bytes());
    assert!(matches!(
        from_slice::<Value>(&oversized_pdu),
        Err(Error::DeLengthTooLarge { .. })
    ));
    assert!(matches!(
        from_slice::<Value>(&[0, 2, 0, 0, 0, 0, 0x03, 0xff]),
        Err(Error::DeInvalidLength { length: -1, .. })
    ));
}

#[test]
fn frame_limit_includes_the_header() {
    let v1_header = |payload_len: usize| {
        let mut header = vec![0, 1, BSER_INT32];
        header.extend_from_slice(&i32::try_from(payload_len).unwrap().to_le_bytes());
        header
    };
    let header_len = v1_header(0).len();

    let exact = v1_header(crate::frame::MAX_FRAME_BYTES - header_len);
    assert!(Deserializer::new(SliceRead::new(&exact)).is_ok());

    let oversized = v1_header(crate::frame::MAX_FRAME_BYTES - header_len + 1);
    let Err(error) = Deserializer::new(SliceRead::new(&oversized)) else {
        panic!("frame larger than the total limit was accepted");
    };
    assert!(matches!(
        error,
        Error::DeLengthTooLarge { kind, length, max }
            if kind == "BSER frame"
                && length == crate::frame::MAX_FRAME_BYTES + 1
                && max == crate::frame::MAX_FRAME_BYTES
    ));
}

#[test]
fn templates_reject_invalid_keys_and_bound_expansion() {
    let empty_keys = v2_frame(&[BSER_TEMPLATE, BSER_ARRAY, 0x03, 0x00, 0x03, 0x00]);
    assert!(matches!(
        from_slice::<Value>(&empty_keys),
        Err(Error::DeCustom { .. })
    ));

    let empty_key = v2_frame(&[
        BSER_TEMPLATE,
        BSER_ARRAY,
        0x03,
        0x01,
        BSER_BYTESTRING,
        0x03,
        0x00,
        0x03,
        0x00,
    ]);
    assert!(matches!(
        from_slice::<Value>(&empty_key),
        Err(Error::DeCustom { .. })
    ));

    let integer_key = v2_frame(&[
        BSER_TEMPLATE,
        BSER_ARRAY,
        0x03,
        0x01,
        0x03,
        0x01,
        0x03,
        0x00,
    ]);
    assert!(matches!(
        from_slice::<Value>(&integer_key),
        Err(Error::DeCustom { .. })
    ));

    let item_count = 500_001_i64;
    let mut payload = vec![BSER_TEMPLATE, BSER_ARRAY, 0x03, 0x02];
    for key in [b"a", b"b"] {
        payload.extend_from_slice(&[BSER_BYTESTRING, 0x03, 0x01, key[0]]);
    }
    encode_int(&mut payload, item_count);
    payload.resize(
        payload.len() + usize::try_from(item_count).unwrap(),
        BSER_SKIP,
    );
    assert!(matches!(
        from_slice::<Value>(&v2_frame(&payload)),
        Err(Error::DeLengthTooLarge { kind, .. }) if kind == "template expansion"
    ));
}

/// Payload of `depth` arrays nested in each other, the innermost one empty.
fn nested_arrays(depth: usize) -> Vec<u8> {
    let mut payload = Vec::new();
    for _ in 1..depth {
        payload.extend_from_slice(&[BSER_ARRAY, 0x03, 0x01]);
    }
    payload.extend_from_slice(&[BSER_ARRAY, 0x03, 0x00]);
    payload
}

#[test]
fn recursion_is_limited_to_128_levels() {
    assert!(from_slice::<Value>(&v2_frame(&nested_arrays(128))).is_ok());
    assert!(matches!(
        from_slice::<Value>(&v2_frame(&nested_arrays(129))),
        Err(Error::DeRecursionLimitExceeded { .. })
    ));
}

#[test]
fn sibling_containers_do_not_consume_depth() {
    // 300 empty arrays side by side, then one 128-deep chain.
    let mut payload = vec![BSER_ARRAY, 0x04];
    payload.extend_from_slice(&301_i16.to_le_bytes());
    for _ in 0..300 {
        payload.extend_from_slice(&[BSER_ARRAY, 0x03, 0x00]);
    }
    payload.extend_from_slice(&nested_arrays(127));
    assert!(from_slice::<Value>(&v2_frame(&payload)).is_ok());
}

#[test]
fn zero_progress_reader_returns_an_error() {
    struct ZeroReader;

    impl std::io::Read for ZeroReader {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            Ok(0)
        }
    }

    assert!(matches!(
        from_reader::<_, Value>(ZeroReader),
        Err(Error::DeReader { .. })
    ));
}

#[test]
fn short_reads_still_decode_a_valid_frame() {
    struct OneByteReader(Cursor<&'static [u8]>);

    impl std::io::Read for OneByteReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let mut byte = [0; 1];
            let read = self.0.read(&mut byte)?;
            if read == 1 {
                buf[0] = byte[0];
            }
            Ok(read)
        }
    }

    let decoded: Files = from_reader(OneByteReader(Cursor::new(COMPACT_FILES))).unwrap();
    assert_eq!(
        decoded.files.iter().map(|f| f.size).collect::<Vec<_>>(),
        [384, 3200]
    );
}

fn corpus_hex(input: &str) -> Vec<u8> {
    hex::decode(input.split_whitespace().collect::<String>()).expect("fixture hex must be valid")
}

#[test]
fn protocol_corpus_preserves_envelopes_byte_strings_templates_and_singletons() {
    for (fixture, field) in [
        (
            include_str!("../../../../tests/protocol-corpus/success-envelope.hex"),
            "version",
        ),
        (
            include_str!("../../../../tests/protocol-corpus/error-envelope.hex"),
            "error",
        ),
        (
            include_str!("../../../../tests/protocol-corpus/unilateral-envelope.hex"),
            "unilateral",
        ),
    ] {
        let Value::Object(fields) = from_slice::<Value>(&corpus_hex(fixture)).unwrap() else {
            panic!("corpus envelope should be an object");
        };
        assert!(fields.contains_key(field));
    }

    let Value::Object(byte_string) = from_slice::<Value>(&corpus_hex(include_str!(
        "../../../../tests/protocol-corpus/byte-string.hex"
    )))
    .unwrap() else {
        panic!("byte-string corpus value should be an object");
    };
    assert!(matches!(
        byte_string.get("name"),
        Some(Value::ByteString(bytes)) if **bytes == [0xff, 0x00]
    ));

    let Value::Array(rows) = from_slice::<Value>(&corpus_hex(include_str!(
        "../../../../tests/protocol-corpus/template-skip-null.hex"
    )))
    .unwrap() else {
        panic!("template corpus value should be an array");
    };
    let Value::Object(first) = &rows[0] else {
        panic!("first template row should be an object");
    };
    assert_eq!(first.get("ghi"), Some(&Value::Null));
    let Value::Object(second) = &rows[1] else {
        panic!("second template row should be an object");
    };
    assert!(!second.contains_key("def"));

    let Value::Object(result) = from_slice::<Value>(&corpus_hex(include_str!(
        "../../../../tests/protocol-corpus/singleton-result.hex"
    )))
    .unwrap() else {
        panic!("singleton corpus value should be an object");
    };
    let Some(Value::Array(files)) = result.get("files") else {
        panic!("singleton corpus result should contain files");
    };
    assert_eq!(files.len(), 1);
    assert!(
        matches!(&files[0], Value::Object(file) if matches!(file.get("exists"), Some(Value::Bool(true))) && matches!(file.get("size"), Some(Value::Integer(1))))
    );
}

#[test]
fn protocol_corpus_rejects_malformed_nested_lengths_and_boundaries() {
    for fixture in [
        include_str!("../../../../tests/protocol-corpus/malformed-negative-nested-length.hex"),
        include_str!("../../../../tests/protocol-corpus/malformed-payload-boundary.hex"),
    ] {
        assert!(from_slice::<Value>(&corpus_hex(fixture)).is_err());
    }
}

/// Corrupting valid frames must never panic. Seeds are real frames so that
/// mutations reach the parser instead of failing the magic check.
#[test]
#[ignore = "scheduled bounded codec fuzz regression"]
fn bounded_codec_fuzz_regression() {
    let seeds = [
        include_str!("../../../../tests/protocol-corpus/success-envelope.hex"),
        include_str!("../../../../tests/protocol-corpus/error-envelope.hex"),
        include_str!("../../../../tests/protocol-corpus/unilateral-envelope.hex"),
        include_str!("../../../../tests/protocol-corpus/byte-string.hex"),
        include_str!("../../../../tests/protocol-corpus/template-skip-null.hex"),
        include_str!("../../../../tests/protocol-corpus/singleton-result.hex"),
    ]
    .map(corpus_hex);
    let mut state = 0x6a09_e667_f3bc_c909_u64;
    let mut next = || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        (state >> 32) as usize
    };

    for _ in 0..20_000 {
        let mut input = seeds[next() % seeds.len()].clone();
        for _ in 0..=next() % 3 {
            let index = next() % input.len();
            input[index] = next().to_le_bytes()[0];
        }
        input.truncate(next() % (input.len() + 1));
        let _ = from_slice::<Value>(&input);
    }
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
enum Kind {
    #[serde(rename = "d")]
    Directory,
    #[serde(rename = "f")]
    File,
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
struct KindRow {
    kind: Kind,
}

#[test]
fn template_rows_decode_unit_enum_fields() {
    // Template with one key "kind" and rows "d", "f".
    let frame = v2_frame(
        &[
            &[BSER_TEMPLATE, BSER_ARRAY, 0x03, 0x01][..],
            b"\x02\x03\x04kind\x03\x02\x02\x03\x01d\x02\x03\x01f",
        ]
        .concat(),
    );
    let rows: Vec<KindRow> = from_slice(&frame).unwrap();
    assert_eq!(
        rows,
        [
            KindRow {
                kind: Kind::Directory
            },
            KindRow { kind: Kind::File }
        ]
    );
}
