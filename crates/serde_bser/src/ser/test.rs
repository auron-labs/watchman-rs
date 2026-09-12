/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::f64::consts;
use std::io;

use serde::Serialize;

use super::SerializerOptions;
use super::serialize;
use super::serialize_v1;
use super::serialize_with_options;

#[derive(Debug, Serialize)]
#[allow(clippy::enum_variant_names)]
enum TestEnum {
    TestUnit,
    TestNewtype(#[serde(with = "serde_bytes")] &'static [u8]),
    TestTuple(i8, u64),
    TestStruct { abc: (), def: char },
}

#[derive(Debug, Serialize)]
struct SerializeStruct {
    test_list: Vec<i32>,
    test_tuple: (String, Option<f64>),
    test_enum: TestEnum,
    test_enum_list: Vec<TestEnum>,
}

#[derive(Debug, Serialize)]
struct SerializeV1Fixture {
    name: String,
    values: Vec<i32>,
    enabled: bool,
}

const BASIC_SERIALIZED: &[u8] = b"\x00\x02\x00\x00\x00\x00\x04\xcb\x00\x01\x03\x04\x02\x03\t\
                                   test_list\x00\x03\x05\x03\x03\x03\x04\x03*\x04\xdb\x03\x05\x00\
                                   \x00\x08\x00\x02\x03\ntest_tuple\x00\x03\x02\r\x03\x03foo\x07\
                                   \x18-DT\xfb!\t@\x02\x03\ttest_enum\r\x03\x08TestUnit\x02\x03\x0e\
                                   test_enum_list\x00\x03\x03\x01\x03\x01\x02\x03\x0bTestNewtype\
                                   \x02\x03\tBSER test\x01\x03\x01\x02\x03\tTestTuple\x00\x03\x02\x03*\
                                   \x06\xff\xff\xff\xff\xff\xff\xff\x7f\x01\x03\x01\x02\x03\n\
                                   TestStruct\x00\x03\x02\x02\x03\x03abc\n\x02\x03\x03\
                                   def\r\x03\x04\xf0\x9f\x92\xa9";

const BASIC_V1_SERIALIZED: &[u8] = b"\x00\x01\x053\x00\x00\x00\x01\x03\x03\x02\x03\x04name\
                                      \x02\x03\x08watchman\x02\x03\x06values\x00\x03\x03\x03\x07\
                                      \x03*\x04\x00\x04\x02\x03\x07enabled\x08";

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

#[test]
fn test_basic_serialize_v1() {
    let to_serialize = SerializeV1Fixture {
        name: "watchman".into(),
        values: vec![7, 42, 1024],
        enabled: true,
    };

    let out = serialize_v1(Vec::new(), to_serialize).unwrap();

    assert_eq!(out, BASIC_V1_SERIALIZED);
    assert_eq!(out[1], 1);
    assert_eq!(out[2], 5);
    assert_eq!(i32::from_le_bytes(out[3..7].try_into().unwrap()), 51);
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
fn test_serializer_rejects_unsupported_wire_versions() {
    let error = serialize_with_options(
        Vec::new(),
        "hello",
        SerializerOptions {
            version: 3,
            capabilities: 0,
            error: false,
        },
    )
    .unwrap_err();

    assert!(matches!(
        error,
        crate::Error::SerUnsupportedVersion { version: 3 }
    ));
}

#[derive(Debug)]
struct ShortWriter {
    writes_before_zero: usize,
}

impl io::Write for ShortWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.writes_before_zero == 0 {
            return Ok(0);
        }
        self.writes_before_zero -= 1;
        Ok(buf.len().min(1))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn serializer_terminates_on_zero_progress_writer() {
    let error = serialize_v1(
        ShortWriter {
            writes_before_zero: 7,
        },
        "hello",
    )
    .unwrap_err();
    assert!(matches!(error, crate::Error::Io(error) if error.kind() == io::ErrorKind::WriteZero));
}
