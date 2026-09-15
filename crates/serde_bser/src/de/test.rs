/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::Cursor;

use maplit::hashmap;
use serde::Deserialize;

use crate::de::Bunser;
use crate::de::Deserializer;
use crate::de::SliceRead;
use crate::from_reader;
use crate::from_slice;
use crate::header::BSER_ARRAY;
use crate::header::BSER_BYTESTRING;
use crate::header::BSER_FALSE;
use crate::header::BSER_INT32;
use crate::header::BSER_OBJECT;
use crate::header::BSER_SKIP;
use crate::header::BSER_TEMPLATE;
use crate::header::BSER_TRUE;
use crate::header::BSER_UTF8STRING;
use crate::value::Value;

const BASIC_V1_SERIALIZED: &[u8] = b"\x00\x01\x053\x00\x00\x00\x01\x03\x03\r\x03\x04name\
                                  \r\x03\x08watchman\r\x03\x06values\x00\x03\x03\x03\x07\
                                  \x03*\x04\x00\x04\r\x03\x07enabled\x08";

#[derive(Debug, Eq, PartialEq)]
struct V1Fixture {
    name: Vec<u8>,
    values: Vec<i64>,
    enabled: bool,
}

fn decode_utf8string(bunser: &mut Bunser<SliceRead<'_>>) -> Vec<u8> {
    assert_eq!(bunser.peek().unwrap(), BSER_UTF8STRING);
    bunser.discard();
    let len = bunser.check_next_int().unwrap();
    bunser.read_bytes(len).unwrap().get_ref().to_vec()
}

fn decode_array_of_ints(bunser: &mut Bunser<SliceRead<'_>>) -> Vec<i64> {
    assert_eq!(bunser.peek().unwrap(), BSER_ARRAY);
    bunser.discard();
    let len = bunser.check_next_int().unwrap();
    (0..len).map(|_| bunser.check_next_int().unwrap()).collect()
}

fn decode_bool(bunser: &mut Bunser<SliceRead<'_>>) -> bool {
    match bunser.peek().unwrap() {
        BSER_TRUE => {
            bunser.discard();
            true
        }
        BSER_FALSE => {
            bunser.discard();
            false
        }
        other => panic!("unexpected bool byte: {other}"),
    }
}

// For "from_reader" data in owned and for "from_slice" data is borrowed

#[derive(Debug, Deserialize, Eq, Hash, PartialEq)]
struct Bytestring<'a>(#[serde(borrow)] Cow<'a, [u8]>);

impl<'a> From<&'a [u8]> for Bytestring<'a> {
    fn from(value: &'a [u8]) -> Self {
        Bytestring(Cow::Borrowed(value))
    }
}

impl<'a, 'b> PartialEq<&'b [u8]> for Bytestring<'a> {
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
#[allow(clippy::enum_variant_names)]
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
#[allow(clippy::enum_variant_names)]
enum StringVariant {
    TestUnit,
    TestNewtype(String),
    TestTuple(String, String),
    TestStruct { abc: String, def: String },
}

#[test]
fn test_bunser_decodes_v1_fixture_payload() {
    assert_eq!(BASIC_V1_SERIALIZED[1], 1);
    assert_eq!(
        i32::from_le_bytes(BASIC_V1_SERIALIZED[3..7].try_into().unwrap()),
        51
    );

    let mut bunser = Bunser::new(SliceRead::new(&BASIC_V1_SERIALIZED[7..]));

    assert_eq!(bunser.peek().unwrap(), BSER_OBJECT);
    bunser.discard();
    assert_eq!(bunser.check_next_int().unwrap(), 3);

    let decoded = V1Fixture {
        name: {
            assert_eq!(decode_utf8string(&mut bunser), b"name");
            decode_utf8string(&mut bunser)
        },
        values: {
            assert_eq!(decode_utf8string(&mut bunser), b"values");
            decode_array_of_ints(&mut bunser)
        },
        enabled: {
            assert_eq!(decode_utf8string(&mut bunser), b"enabled");
            decode_bool(&mut bunser)
        },
    };

    assert_eq!(
        decoded,
        V1Fixture {
            name: b"watchman".to_vec(),
            values: vec![7, 42, 1024],
            enabled: true,
        }
    );
    assert_eq!(bunser.read_count() as usize, BASIC_V1_SERIALIZED.len() - 7);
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

    let reader = Cursor::new(v1.to_vec());
    let decoded: Vec<String> = from_reader(reader).unwrap();
    assert_eq!(decoded, vec!["get-pid"]);
}

#[test]
fn public_decoder_rejects_unsupported_wire_versions() {
    let error = from_slice::<Vec<String>>(b"\x00\x03\x05\x01\x00\x00\x00\x0a").unwrap_err();

    assert!(matches!(
        error,
        crate::Error::DeInvalidMagic { magic } if magic == vec![0, 3]
    ));
}

#[test]
fn test_basic_array() {
    let bser_v2 =
        b"\x00\x02\x00\x00\x00\x00\x05\x11\x00\x00\x00\x00\x03\x02\x02\x03\x03Tom\x02\x03\x05Jerry";
    let decoded = from_slice::<BytestringArray<'_>>(bser_v2).unwrap();
    assert_eq!(decoded.0, vec![&b"Tom"[..], &b"Jerry"[..]]);

    let reader = Cursor::new(bser_v2.to_vec());
    let decoded: Vec<String> = from_reader(reader).unwrap();
    let expected = vec!["Tom", "Jerry"];
    assert_eq!(decoded, expected);
}

#[test]
fn test_basic_object() {
    let bser_v2 =
        b"\x00\x02\x00\x00\x00\x00\x05\x0f\x00\x00\x00\x01\x03\x01\x02\x03\x03abc\x02\x03\x03def";
    let decoded = from_slice::<BytestringObject<'_>>(bser_v2).unwrap();
    let expected = hashmap! {
        Bytestring::from(&b"abc"[..]) => Bytestring::from(&b"def"[..])
    };
    assert_eq!(decoded.0, expected);

    let reader = Cursor::new(bser_v2.to_vec());
    let decoded: HashMap<String, String> = from_reader(reader).unwrap();
    let expected = hashmap! {
        "abc".into() => "def".into()
    };
    assert_eq!(decoded, expected);
}

#[test]
fn test_basic_tuple() {
    let bser_v2 =
        b"\x00\x02\x00\x00\x00\x00\x05\x11\x00\x00\x00\x00\x03\x02\x02\x03\x03Tom\x02\x03\x05Jerry";
    let decoded = from_slice::<TwoBytestrings<'_>>(bser_v2).unwrap();
    assert_eq!(decoded.0, &b"Tom"[..]);
    assert_eq!(decoded.1, &b"Jerry"[..]);

    let reader = Cursor::new(bser_v2.to_vec());
    let decoded: (String, String) = from_reader(reader).unwrap();
    let expected: (String, String) = ("Tom".into(), "Jerry".into());
    assert_eq!(decoded, expected);
}

#[test]
fn test_bare_variant() {
    // "TestUnit"
    let bser_v2 = b"\x00\x02\x00\x00\x00\x00\x05\x0b\x00\x00\x00\x02\x03\x08TestUnit";
    let decoded = from_slice::<BytestringVariant<'_>>(bser_v2).unwrap();
    assert_eq!(decoded, BytestringVariant::TestUnit);

    let reader = Cursor::new(bser_v2.to_vec());
    let decoded: StringVariant = from_reader(reader).unwrap();
    assert_eq!(decoded, StringVariant::TestUnit);
}

#[test]
fn test_unit_variant() {
    // {"TestUnit": null}
    let bser_v2 = b"\x00\x02\x00\x00\x00\x00\x05\x0f\x00\x00\x00\x01\x03\x01\x02\x03\x08TestUnit\n";
    let decoded = from_slice::<BytestringVariant<'_>>(bser_v2).unwrap();
    assert_eq!(decoded, BytestringVariant::TestUnit);

    let reader = Cursor::new(bser_v2.to_vec());
    let decoded: StringVariant = from_reader(reader).unwrap();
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

    let reader = Cursor::new(bser_v2.to_vec());
    let decoded: StringVariant = from_reader(reader).unwrap();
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

    let reader = Cursor::new(bser_v2.to_vec());
    let decoded: StringVariant = from_reader(reader).unwrap();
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

    let reader = Cursor::new(bser_v2.to_vec());
    let decoded: StringVariant = from_reader(reader).unwrap();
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

    let reader = Cursor::new(bser_v2.to_vec());
    let decoded: Vec<TemplateObject> = from_reader(reader).unwrap();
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

#[test]
fn test_compact_arrays() {
    // {
    //  "files": [
    //      {
    //          "name": "fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug",
    //          "size": 384
    //      },
    //      {
    //          "name": "fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug/deps",
    //          "size": 3200
    //      },
    //   ]
    // }

    let bser_v2 = b"\x00\x02\x00\x00\x00\x00\x04\xeb\x00\x01\x03\x04\x02\x03\x05files\x0b\x00\x03\x02\x0d\x03\x04name\x0d\x03\x04size\x03\x02\x02\x038fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug\x04\x80\x01\x02\x03\x3dfbcode/scm/hg/lib/hg_watchman_client/tester/target/debug/deps\x04\x80\x0c\x02\x03\x05clock\x0d\x03\x19c\x3a1525428959\x3a45796\x3a2\x3a7717\x02\x03\x11is_fresh_instance\x09\x02\x03\x07version\x0d\x03\x054.9.1";

    let decoded = from_slice::<BytestringFiles<'_>>(bser_v2).unwrap();

    assert_eq!(
        decoded,
        BytestringFiles {
            files: vec![
                BytestringFileInfo {
                    name: (&b"fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug"[..]).into(),
                    size: 384,
                },
                BytestringFileInfo {
                    name: (&b"fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug/deps"[..])
                        .into(),
                    size: 3200,
                },
            ],
        }
    );

    let reader = Cursor::new(bser_v2.to_vec());
    let decoded: Files = from_reader(reader).unwrap();

    assert_eq!(
        decoded,
        Files {
            files: vec![
                FileInfo {
                    name: "fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug".into(),
                    size: 384,
                },
                FileInfo {
                    name: "fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug/deps".into(),
                    size: 3200,
                },
            ],
        }
    );
}

#[test]
fn test_compact_arrays_untagged_enum() {
    let bser_v2 = b"\x00\x02\x00\x00\x00\x00\x04\xeb\x00\x01\x03\x04\x02\x03\x05files\x0b\x00\x03\x02\x0d\x03\x04name\x0d\x03\x04size\x03\x02\x02\x038fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug\x04\x80\x01\x02\x03\x3dfbcode/scm/hg/lib/hg_watchman_client/tester/target/debug/deps\x04\x80\x0c\x02\x03\x05clock\x0d\x03\x19c\x3a1525428959\x3a45796\x3a2\x3a7717\x02\x03\x11is_fresh_instance\x09\x02\x03\x07version\x0d\x03\x054.9.1";

    let decoded =
        from_slice::<RequestResult<BytestringFiles<'_>, BytestringRequestError<'_>>>(bser_v2)
            .unwrap();

    assert_eq!(
        decoded,
        RequestResult::Ok(BytestringFiles {
            files: vec![
                BytestringFileInfo {
                    name: (&b"fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug"[..]).into(),
                    size: 384,
                },
                BytestringFileInfo {
                    name: (&b"fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug/deps"[..])
                        .into(),
                    size: 3200,
                },
            ],
        })
    );

    let reader = Cursor::new(bser_v2.to_vec());

    let decoded: RequestResult<Files, RequestError> = from_reader(reader).unwrap();

    assert_eq!(
        decoded,
        RequestResult::Ok(Files {
            files: vec![
                FileInfo {
                    name: "fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug".into(),
                    size: 384,
                },
                FileInfo {
                    name: "fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug/deps".into(),
                    size: 3200,
                },
            ],
        })
    );
}

#[test]
// non compact arrays
fn test_arrays() {
    // {
    //    "files": [
    //      {
    //          "name": "fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug",
    //          "size": 384
    //      },
    //      {
    //          "name": "fbcode/scm/hg/lib/hg_watchman_client/tester",
    //          "size": 224
    //      }
    //    ]
    // }

    let bser_v2 = b"\x00\x02\x00\x00\x00\x00\x04\xea\x00\x01\x03\x04\x02\x03\x07version\x02\x03\x054.9.1\x02\x03\x11is_fresh_instance\x09\x02\x03\x05clock\x02\x03\x19c\x3a1525428959\x3a45796\x3a2\x3a9642\x02\x03\x05files\x00\x03\x02\x01\x03\x02\x02\x03\x04size\x04\x80\x01\x02\x03\x04name\x02\x038fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug\x01\x03\x02\x02\x03\x04size\x04\xe0\x00\x02\x03\x04name\x02\x03\x2bfbcode/scm/hg/lib/hg_watchman_client/tester";

    let decoded = from_slice::<BytestringFiles<'_>>(bser_v2).unwrap();

    assert_eq!(
        decoded,
        BytestringFiles {
            files: vec![
                BytestringFileInfo {
                    name: (&b"fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug"[..]).into(),
                    size: 384,
                },
                BytestringFileInfo {
                    name: (&b"fbcode/scm/hg/lib/hg_watchman_client/tester"[..]).into(),
                    size: 224,
                },
            ],
        }
    );

    let reader = Cursor::new(bser_v2.to_vec());
    let decoded: Files = from_reader(reader).unwrap();

    assert_eq!(
        decoded,
        Files {
            files: vec![
                FileInfo {
                    name: "fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug".into(),
                    size: 384,
                },
                FileInfo {
                    name: "fbcode/scm/hg/lib/hg_watchman_client/tester".into(),
                    size: 224,
                },
            ],
        }
    );
}

#[test]
// non compact arrays
fn test_arrays_untagged_enum() {
    let bser_v2 = b"\x00\x02\x00\x00\x00\x00\x04\xea\x00\x01\x03\x04\x02\x03\x07version\x02\x03\x054.9.1\x02\x03\x11is_fresh_instance\x09\x02\x03\x05clock\x02\x03\x19c\x3a1525428959\x3a45796\x3a2\x3a9642\x02\x03\x05files\x00\x03\x02\x01\x03\x02\x02\x03\x04size\x04\x80\x01\x02\x03\x04name\x02\x038fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug\x01\x03\x02\x02\x03\x04size\x04\xe0\x00\x02\x03\x04name\x02\x03\x2bfbcode/scm/hg/lib/hg_watchman_client/tester";

    let decoded =
        from_slice::<RequestResult<BytestringFiles<'_>, BytestringRequestError<'_>>>(bser_v2)
            .unwrap();

    assert_eq!(
        decoded,
        RequestResult::Ok(BytestringFiles {
            files: vec![
                BytestringFileInfo {
                    name: (&b"fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug"[..]).into(),
                    size: 384,
                },
                BytestringFileInfo {
                    name: (&b"fbcode/scm/hg/lib/hg_watchman_client/tester"[..]).into(),
                    size: 224,
                },
            ],
        })
    );

    let reader = Cursor::new(bser_v2.to_vec());
    let decoded: RequestResult<Files, RequestError> = from_reader(reader).unwrap();

    assert_eq!(
        decoded,
        RequestResult::Ok(Files {
            files: vec![
                FileInfo {
                    name: "fbcode/scm/hg/lib/hg_watchman_client/tester/target/debug".into(),
                    size: 384,
                },
                FileInfo {
                    name: "fbcode/scm/hg/lib/hg_watchman_client/tester".into(),
                    size: 224,
                },
            ],
        })
    );
}

fn append_int(bytes: &mut Vec<u8>, value: i64) {
    if (-128..=127).contains(&value) {
        bytes.extend_from_slice(&[crate::header::BSER_INT8, value as u8]);
    } else if (i16::MIN as i64..=i16::MAX as i64).contains(&value) {
        bytes.push(crate::header::BSER_INT16);
        bytes.extend_from_slice(&(value as i16).to_le_bytes());
    } else if (i32::MIN as i64..=i32::MAX as i64).contains(&value) {
        bytes.push(crate::header::BSER_INT32);
        bytes.extend_from_slice(&(value as i32).to_le_bytes());
    } else {
        bytes.push(crate::header::BSER_INT64);
        bytes.extend_from_slice(&value.to_le_bytes());
    }
}

fn v2_frame(payload: &[u8]) -> Vec<u8> {
    let mut frame = vec![0, 2, 0, 0, 0, 0];
    append_int(&mut frame, payload.len() as i64);
    frame.extend_from_slice(payload);
    frame
}

#[test]
fn malformed_lengths_and_payload_boundaries_return_errors() {
    for payload in [
        vec![BSER_ARRAY, 0x03, 0xff],
        vec![BSER_OBJECT, 0x03, 0xff],
        vec![
            BSER_ARRAY, 0x06, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f,
        ],
        vec![BSER_BYTESTRING, 0x03, 0xff],
        vec![
            BSER_BYTESTRING,
            0x06,
            0xff,
            0xff,
            0xff,
            0xff,
            0xff,
            0xff,
            0xff,
            0x7f,
        ],
        vec![BSER_BYTESTRING, 0x03, 0x03, b'x'],
    ] {
        assert!(
            from_slice::<Value>(&v2_frame(&payload)).is_err(),
            "malformed payload unexpectedly decoded: {payload:?}"
        );
    }

    let mut oversized_pdu = vec![0, 2, 0, 0, 0, 0, crate::header::BSER_INT64];
    oversized_pdu.extend_from_slice(&i64::MAX.to_le_bytes());
    assert!(from_slice::<Value>(&oversized_pdu).is_err());

    assert!(from_slice::<Value>(&[0, 2, 0, 0, 0, 0, 0x03, 0xff]).is_err());
}

#[test]
fn direct_decoder_enforces_total_frame_limit() {
    fn v1_header(payload_len: usize) -> Vec<u8> {
        let mut header = vec![0, 1, BSER_INT32];
        header.extend_from_slice(&(payload_len as i32).to_le_bytes());
        header
    }

    let header_len = v1_header(0).len();
    let exact_payload_len = crate::frame::MAX_FRAME_BYTES - header_len;
    let exact = v1_header(exact_payload_len);
    let pdu = Bunser::new(SliceRead::new(&exact)).read_pdu().unwrap();
    assert_eq!(pdu.len, exact_payload_len as i64);

    let oversized = v1_header(crate::frame::MAX_FRAME_BYTES);
    let Err(error) = Bunser::new(SliceRead::new(&oversized)).read_pdu() else {
        panic!("frame larger than the total limit was accepted");
    };
    assert!(matches!(
        error,
        crate::Error::DeLengthTooLarge { kind, length, max }
            if kind == "BSER frame"
                && length == crate::frame::MAX_FRAME_BYTES + header_len
                && max == crate::frame::MAX_FRAME_BYTES
    ));
}

#[test]
fn templates_reject_invalid_keys_and_bound_expansion() {
    let empty_keys = v2_frame(&[BSER_TEMPLATE, BSER_ARRAY, 0x03, 0x00, 0x03, 0x00]);
    assert!(from_slice::<Value>(&empty_keys).is_err());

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
    assert!(from_slice::<Value>(&empty_key).is_err());

    let invalid_key = v2_frame(&[
        BSER_TEMPLATE,
        BSER_ARRAY,
        0x03,
        0x01,
        0x03,
        0x01,
        0x03,
        0x00,
    ]);
    assert!(from_slice::<Value>(&invalid_key).is_err());

    let item_count = 500_001_i64;
    let mut payload = vec![BSER_TEMPLATE, BSER_ARRAY, 0x03, 0x02];
    for key in [b"a", b"b"] {
        payload.extend_from_slice(&[BSER_BYTESTRING, 0x03, 0x01, key[0]]);
    }
    append_int(&mut payload, item_count);
    payload.resize(payload.len() + item_count as usize, BSER_SKIP);
    assert!(from_slice::<Value>(&v2_frame(&payload)).is_err());
}

#[test]
fn template_skip_is_missing_in_dynamic_values() {
    let bser_v2 = b"\x00\x02\x00\x00\x00\x00\x05(\x00\x00\x00\x0b\x00\x03\x03\x02\x03\x03abc\x02\x03\x03def\x02\x03\x03ghi\x03\x02\x03{\x02\x03\x03bar\n\x04\xc8\x01\x0c\x04\x15\x03";
    let Value::Array(rows) = from_slice::<Value>(bser_v2).unwrap() else {
        panic!("expected template array");
    };
    let Value::Object(second) = &rows[1] else {
        panic!("expected template row object");
    };
    assert!(!second.contains_key("def"));
    assert_eq!(second.get("ghi"), Some(&Value::Integer(789)));
}

#[test]
fn zero_progress_reader_returns_an_error() {
    struct ZeroReader;

    impl std::io::Read for ZeroReader {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            Ok(0)
        }
    }

    assert!(from_reader::<_, Value>(ZeroReader).is_err());
}

#[test]
fn short_reader_still_decodes_a_valid_frame() {
    struct OneByteReader(Cursor<Vec<u8>>);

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

    let frame = v2_frame(&[crate::header::BSER_TRUE]);
    assert_eq!(
        from_reader::<_, Value>(OneByteReader(Cursor::new(frame))).unwrap(),
        Value::Bool(true)
    );
}

fn corpus_hex(input: &str) -> Vec<u8> {
    let digits: Vec<_> = input
        .bytes()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect();
    assert_eq!(
        digits.len() % 2,
        0,
        "fixture hex must contain complete bytes"
    );
    digits
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let text = std::str::from_utf8(pair).expect("fixture hex must be ASCII");
            u8::from_str_radix(text, 16).expect("fixture hex must be valid")
        })
        .collect()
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

#[test]
#[ignore = "scheduled bounded codec fuzz regression"]
fn bounded_codec_fuzz_regression() {
    let mut state = 0x6a09_e667_f3bc_c909_u64;
    for _ in 0..20_000 {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        let len = (state as usize % 256) + 1;
        let mut input = vec![0; len];
        for byte in &mut input {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            *byte = (state >> 32) as u8;
        }
        let _ = from_slice::<Value>(&input);
    }
}
