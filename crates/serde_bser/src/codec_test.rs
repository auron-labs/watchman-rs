/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::borrow::Cow;
use std::collections::HashMap;
use std::f64::consts;
use std::io::Cursor;

use proptest::prelude::*;
use serde::Deserialize;
use serde::Serialize;

use crate::Error;
use crate::SerializerOptions;
use crate::frame::{Limits, MAX_FRAME_BYTES, MAX_REQUEST_ITEMS};
use crate::from_reader;
use crate::from_slice;
use crate::from_slice_with_header;
use crate::from_slice_with_limits;
use crate::opcode::BSER_ARRAY;
use crate::opcode::BSER_BYTESTRING;
use crate::opcode::BSER_INT32;
use crate::opcode::BSER_OBJECT;
use crate::opcode::BSER_SKIP;
use crate::opcode::BSER_TEMPLATE;
use crate::opcode::BSER_UTF8STRING;
use crate::serialize;
use crate::serialize_v1;
use crate::serialize_with_options;
use crate::value::Value;

const BASIC_V1_SERIALIZED: &[u8] = b"\x00\x01\x053\x00\x00\x00\x01\x03\x03\x02\x03\x04name\
                                      \x02\x03\x08watchman\x02\x03\x06values\x00\x03\x03\x03\x07\
                                      \x03*\x04\x00\x04\x02\x03\x07enabled\x08";

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
struct V1Fixture {
    name: String,
    values: Vec<i64>,
    enabled: bool,
}

fn basic_v1_fixture() -> V1Fixture {
    V1Fixture {
        name: "watchman".into(),
        values: vec![7, 42, 1024],
        enabled: true,
    }
}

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
fn v1_frame_encodes_and_decodes_with_wire_metadata() {
    assert_eq!(
        serialize_v1(Vec::new(), basic_v1_fixture()).unwrap(),
        BASIC_V1_SERIALIZED
    );

    let (decoded, header) = from_slice_with_header::<V1Fixture>(BASIC_V1_SERIALIZED).unwrap();
    assert_eq!(decoded, basic_v1_fixture());
    assert_eq!((header.version, header.capabilities), (1, 0));
    assert_eq!(header.total_len, BASIC_V1_SERIALIZED.len());
    assert_eq!(
        from_reader::<_, V1Fixture>(Cursor::new(BASIC_V1_SERIALIZED)).unwrap(),
        basic_v1_fixture()
    );
}

#[test]
fn v2_frame_exposes_its_capabilities() {
    let (decoded, header) =
        from_slice_with_header::<Vec<bool>>(b"\x00\x02\x03\x00\x00\x00\x03\x03\x00\x03\x00")
            .unwrap();
    assert_eq!(decoded, [] as [bool; 0]);
    assert_eq!((header.version, header.capabilities), (2, 3));
}

#[test]
fn trailing_bytes_inside_the_declared_payload_are_rejected() {
    assert!(matches!(
        from_slice_with_header::<Vec<bool>>(b"\x00\x02\x00\x00\x00\x00\x03\x04\x00\x03\x00\x0a"),
        Err(Error::DeEof { .. })
    ));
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
enum RequestResult<T, E> {
    Error(E),
    Ok(T),
}

#[derive(Debug, Deserialize, PartialEq)]
struct FileInfo {
    name: String,
    size: u32,
}

#[derive(Debug, Deserialize, PartialEq)]
struct Files {
    files: Vec<FileInfo>,
}

#[derive(Debug, Deserialize, PartialEq)]
struct RequestError {
    error: String,
}

#[derive(Debug, Deserialize, PartialEq)]
struct BytestringFileInfo<'a> {
    #[serde(borrow)]
    name: Bytestring<'a>,
    size: u32,
}

#[derive(Debug, Deserialize, PartialEq)]
struct BytestringFiles<'a> {
    #[serde(borrow)]
    files: Vec<BytestringFileInfo<'a>>,
}

#[derive(Debug, Deserialize, PartialEq)]
struct BytestringRequestError<'a> {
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

/// A v2 frame with a hand-written INT32 length, independent of the encoder.
fn v2_frame(payload: &[u8]) -> Vec<u8> {
    let mut frame = vec![0, 2, 0, 0, 0, 0, BSER_INT32];
    frame.extend_from_slice(&i32::try_from(payload.len()).unwrap().to_le_bytes());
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
    let mut oversized_pdu = vec![0, 2, 0, 0, 0, 0, crate::opcode::BSER_INT64];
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
fn request_limits_bound_items_and_frames_but_response_limits_do_not() {
    let mut items = vec![BSER_ARRAY, BSER_INT32];
    items.extend_from_slice(&i32::try_from(MAX_REQUEST_ITEMS + 1).unwrap().to_le_bytes());
    items.resize(
        items.len() + MAX_REQUEST_ITEMS + 1,
        crate::opcode::BSER_TRUE,
    );
    let items = v2_frame(&items);

    let mut string = vec![BSER_BYTESTRING, BSER_INT32];
    string.extend_from_slice(&i32::try_from(MAX_FRAME_BYTES).unwrap().to_le_bytes());
    string.resize(string.len() + MAX_FRAME_BYTES, b'x');
    let string = v2_frame(&string);

    for frame in [&items, &string] {
        assert!(matches!(
            from_slice_with_limits::<Value>(frame, Limits::REQUEST),
            Err(Error::DeLengthTooLarge { .. })
        ));
        assert!(matches!(
            from_slice::<Value>(frame),
            Err(Error::DeLengthTooLarge { .. })
        ));
        assert!(from_slice_with_limits::<Value>(frame, Limits::RESPONSE).is_ok());
    }
}

#[test]
fn response_limits_still_reject_counts_the_payload_cannot_hold() {
    let huge = i64::MAX.to_le_bytes();
    for opcode in [BSER_ARRAY, BSER_OBJECT, BSER_BYTESTRING] {
        let mut payload = vec![opcode, crate::opcode::BSER_INT64];
        payload.extend_from_slice(&huge);
        assert!(
            matches!(
                from_slice_with_limits::<Value>(&v2_frame(&payload), Limits::RESPONSE),
                Err(Error::DeEof { .. })
            ),
            "{opcode:#x}"
        );
    }
}

#[test]
fn a_reader_that_ends_inside_a_long_string_is_a_truncation_error() {
    let declared = 8 * 1024 * 1024_i32;
    let mut frame = vec![0, 2, 0, 0, 0, 0, BSER_INT32];
    frame.extend_from_slice(&(declared + 6).to_le_bytes());
    frame.extend_from_slice(&[BSER_BYTESTRING, BSER_INT32]);
    frame.extend_from_slice(&declared.to_le_bytes());
    frame.extend_from_slice(b"short");

    let error = from_reader::<_, Value>(Cursor::new(frame)).unwrap_err();
    assert!(matches!(error, Error::DeReader { .. }), "{error:?}");
}

fn decode_error_message(frame: &[u8]) -> String {
    from_slice::<Value>(frame).unwrap_err().to_string()
}

#[test]
fn templates_reject_invalid_keys() {
    let empty_keys = v2_frame(&[BSER_TEMPLATE, BSER_ARRAY, 0x03, 0x00, 0x03, 0x00]);
    assert!(decode_error_message(&empty_keys).contains("must contain at least one key"));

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
    assert!(decode_error_message(&empty_key).contains("keys must not be empty"));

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
    assert!(decode_error_message(&integer_key).contains("expected a string"));
}

#[test]
fn template_expansion_is_bounded() {
    let item_count = 500_001_i32;
    let mut payload = vec![BSER_TEMPLATE, BSER_ARRAY, 0x03, 0x02];
    for key in [b"a", b"b"] {
        payload.extend_from_slice(&[BSER_BYTESTRING, 0x03, 0x01, key[0]]);
    }
    payload.push(BSER_INT32);
    payload.extend_from_slice(&item_count.to_le_bytes());
    payload.resize(
        payload.len() + usize::try_from(item_count).unwrap(),
        BSER_SKIP,
    );
    assert!(matches!(
        from_slice::<Value>(&v2_frame(&payload)),
        Err(Error::DeLengthTooLarge { max: 1_000_000, .. })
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
            include_str!("../../../tests/protocol-corpus/success-envelope.hex"),
            "version",
        ),
        (
            include_str!("../../../tests/protocol-corpus/error-envelope.hex"),
            "error",
        ),
        (
            include_str!("../../../tests/protocol-corpus/unilateral-envelope.hex"),
            "unilateral",
        ),
    ] {
        let Value::Object(fields) = from_slice::<Value>(&corpus_hex(fixture)).unwrap() else {
            panic!("corpus envelope should be an object");
        };
        assert!(fields.contains_key(field));
    }

    let Value::Object(byte_string) = from_slice::<Value>(&corpus_hex(include_str!(
        "../../../tests/protocol-corpus/byte-string.hex"
    )))
    .unwrap() else {
        panic!("byte-string corpus value should be an object");
    };
    assert!(matches!(
        byte_string.get("name"),
        Some(Value::ByteString(bytes)) if **bytes == [0xff, 0x00]
    ));

    let Value::Array(rows) = from_slice::<Value>(&corpus_hex(include_str!(
        "../../../tests/protocol-corpus/template-skip-null.hex"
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
        "../../../tests/protocol-corpus/singleton-result.hex"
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
    assert!(matches!(
        from_slice::<Value>(&corpus_hex(include_str!(
            "../../../tests/protocol-corpus/malformed-negative-nested-length.hex"
        ))),
        Err(Error::DeInvalidLength { length: -1, .. })
    ));
    assert!(matches!(
        from_slice::<Value>(&corpus_hex(include_str!(
            "../../../tests/protocol-corpus/malformed-payload-boundary.hex"
        ))),
        Err(Error::DeEof { .. })
    ));
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 20_000,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// Corrupting valid frames must never panic. Seeds are real frames so that
    /// mutations reach the parser instead of failing the magic check.
    #[test]
    #[ignore = "scheduled bounded codec fuzz regression"]
    fn bounded_codec_fuzz_regression(
        seed in 0..6_usize,
        mutations in prop::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 0..=3),
        keep in any::<prop::sample::Index>(),
    ) {
        let mut input = FUZZ_SEEDS.map(corpus_hex)[seed].clone();
        for (index, byte) in mutations {
            let index = index.index(input.len());
            input[index] = byte;
        }
        input.truncate(keep.index(input.len() + 1));
        let _ = from_slice::<Value>(&input);
    }
}

const FUZZ_SEEDS: [&str; 6] = [
    include_str!("../../../tests/protocol-corpus/success-envelope.hex"),
    include_str!("../../../tests/protocol-corpus/error-envelope.hex"),
    include_str!("../../../tests/protocol-corpus/unilateral-envelope.hex"),
    include_str!("../../../tests/protocol-corpus/byte-string.hex"),
    include_str!("../../../tests/protocol-corpus/template-skip-null.hex"),
    include_str!("../../../tests/protocol-corpus/singleton-result.hex"),
];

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

#[derive(Debug, Serialize)]
#[expect(clippy::enum_variant_names)]
enum TestEnum {
    TestUnit,
    TestNewtype(#[serde(with = "serde_bytes")] &'static [u8]),
    TestTuple(i8, u64),
    TestStruct { abc: (), def: char },
}

#[derive(Debug, Serialize)]
#[expect(
    clippy::struct_field_names,
    reason = "the field names are part of the golden encoding"
)]
struct SerializeStruct {
    test_list: Vec<i32>,
    test_tuple: (String, Option<f64>),
    test_enum: TestEnum,
    test_enum_list: Vec<TestEnum>,
}

const BASIC_SERIALIZED: &[u8] = b"\x00\x02\x00\x00\x00\x00\x04\xcb\x00\x01\x03\x04\x02\x03\t\
                                   test_list\x00\x03\x05\x03\x03\x03\x04\x03*\x04\xdb\x03\x05\x00\
                                   \x00\x08\x00\x02\x03\ntest_tuple\x00\x03\x02\r\x03\x03foo\x07\
                                   \x18-DT\xfb!\t@\x02\x03\ttest_enum\r\x03\x08TestUnit\x02\x03\x0e\
                                   test_enum_list\x00\x03\x03\x01\x03\x01\x02\x03\x0bTestNewtype\
                                   \x02\x03\tBSER test\x01\x03\x01\x02\x03\tTestTuple\x00\x03\x02\x03*\
                                   \x06\xff\xff\xff\xff\xff\xff\xff\x7f\x01\x03\x01\x02\x03\n\
                                   TestStruct\x01\x03\x02\x02\x03\x03abc\n\x02\x03\x03\
                                   def\r\x03\x04\xf0\x9f\x92\xa9";

#[test]
fn test_basic_serialize() {
    let to_serialize = SerializeStruct {
        test_list: vec![3, 4, 42, 987, 2 << 18],
        test_tuple: ("foo".into(), Some(consts::PI)),
        test_enum: TestEnum::TestUnit,
        test_enum_list: vec![
            TestEnum::TestNewtype(&b"BSER test"[..]),
            TestEnum::TestTuple(42, i64::MAX as u64),
            TestEnum::TestStruct {
                abc: (),
                def: '\u{1f4a9}',
            },
        ],
    };

    let out = Vec::new();
    let out = serialize(out, to_serialize).unwrap();
    assert_eq!(out, BASIC_SERIALIZED);
}

#[derive(Serialize)]
struct SingleString {
    message: &'static str,
}

fn expected_single_string(capabilities: u32, string_opcode: u8) -> Vec<u8> {
    let mut expected = vec![0, 2];
    expected.extend_from_slice(&capabilities.to_le_bytes());
    expected.extend_from_slice(&[
        0x03,
        0x15,
        0x01,
        0x03,
        0x01,
        0x02,
        0x03,
        0x07,
        b'm',
        b'e',
        b's',
        b's',
        b'a',
        b'g',
        b'e',
        string_opcode,
        0x03,
        0x05,
        b'h',
        b'e',
        b'l',
        b'l',
        b'o',
    ]);
    expected
}

#[test]
fn test_v2_capability_masks_match_wire_string_contract() {
    for (capabilities, string_opcode) in [(0, 0x0d), (1, 0x02), (2, 0x0d), (3, 0x02)] {
        let output = serialize_with_options(
            Vec::new(),
            SingleString { message: "hello" },
            SerializerOptions::v2(capabilities),
        )
        .unwrap();
        assert_eq!(output, expected_single_string(capabilities, string_opcode));
    }

    let output = serialize_with_options(
        Vec::new(),
        SingleString { message: "hello" },
        SerializerOptions::v2_error(2),
    )
    .unwrap();
    assert_eq!(output, expected_single_string(2, 0x02));
}

#[test]
fn failed_serialization_writes_nothing() {
    #[derive(Serialize)]
    struct TooBig(u64);

    let mut out = Vec::new();
    let error = serialize(&mut out, TooBig(u64::MAX)).unwrap_err();
    assert!(matches!(error, crate::Error::SerU64TooBig { v: u64::MAX }));
    assert_eq!(out, [] as [u8; 0]);
}

#[test]
fn integers_use_the_narrowest_wire_width() {
    let cases: [(i64, &[u8]); 14] = [
        (0, &[0x03, 0x00]),
        (127, &[0x03, 0x7f]),
        (-128, &[0x03, 0x80]),
        (128, &[0x04, 0x80, 0x00]),
        (-129, &[0x04, 0x7f, 0xff]),
        (32_767, &[0x04, 0xff, 0x7f]),
        (32_768, &[0x05, 0x00, 0x80, 0x00, 0x00]),
        (-32_769, &[0x05, 0xff, 0x7f, 0xff, 0xff]),
        (i64::from(i32::MAX), &[0x05, 0xff, 0xff, 0xff, 0x7f]),
        (i64::from(i32::MIN), &[0x05, 0x00, 0x00, 0x00, 0x80]),
        (
            i64::from(i32::MAX) + 1,
            &[0x06, 0x00, 0x00, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00],
        ),
        (
            i64::from(i32::MIN) - 1,
            &[0x06, 0xff, 0xff, 0xff, 0x7f, 0xff, 0xff, 0xff, 0xff],
        ),
        (
            i64::MAX,
            &[0x06, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f],
        ),
        (
            i64::MIN,
            &[0x06, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80],
        ),
    ];

    for (value, payload) in cases {
        let mut expected = vec![0, 2, 0, 0, 0, 0, 0x03, u8::try_from(payload.len()).unwrap()];
        expected.extend_from_slice(payload);
        assert_eq!(serialize(Vec::new(), value).unwrap(), expected, "{value}");
        assert_eq!(from_slice::<i64>(&expected).unwrap(), value, "{value}");
    }
}

#[test]
fn wrong_length_hints_are_errors() {
    struct Hinted(usize);

    impl Serialize for Hinted {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            use serde::ser::SerializeSeq;
            let mut seq = serializer.serialize_seq(Some(self.0))?;
            seq.serialize_element(&1)?;
            seq.end()
        }
    }

    struct HintedMap;

    impl Serialize for HintedMap {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            use serde::ser::SerializeMap;
            let mut map = serializer.serialize_map(Some(2))?;
            map.serialize_entry("a", &1)?;
            map.end()
        }
    }

    assert!(serialize(Vec::new(), Hinted(1)).is_ok());
    for hint in [0, 2] {
        let mut out = Vec::new();
        assert!(matches!(
            serialize(&mut out, Hinted(hint)),
            Err(Error::SerCustom { .. })
        ));
        assert_eq!(out, [] as [u8; 0]);
    }
    assert!(matches!(
        serialize(Vec::new(), HintedMap),
        Err(Error::SerCustom { .. })
    ));
}

#[test]
fn invalid_utf8_is_a_data_error() {
    let in_value = v2_frame(&[BSER_UTF8STRING, 0x03, 0x01, 0xff]);
    assert!(matches!(
        from_slice::<String>(&in_value),
        Err(Error::DeInvalidUtf8 { .. })
    ));

    let in_key = v2_frame(&[
        BSER_OBJECT,
        0x03,
        0x01,
        BSER_BYTESTRING,
        0x03,
        0x01,
        0xff,
        0x0a,
    ]);
    assert!(matches!(
        from_slice::<HashMap<String, bool>>(&in_key),
        Err(Error::DeInvalidUtf8 { .. })
    ));
}
