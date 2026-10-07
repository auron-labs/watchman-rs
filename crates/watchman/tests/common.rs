/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

// Shared test support: each integration test includes this module separately
// and uses only the helpers it needs.
#![allow(dead_code)]

use std::sync::{Mutex, MutexGuard, OnceLock};

use std::ffi::{OsStr, OsString};
#[cfg(unix)]
use std::fmt::Write as _;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::net::UnixListener;
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
#[cfg(unix)]
use std::thread;

#[cfg(unix)]
use watchman::protocol::Encoding;

pub fn env_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

pub fn env_lock_guard() -> MutexGuard<'static, ()> {
    env_lock().lock().unwrap_or_else(|err| err.into_inner())
}

pub struct EnvVarGuard {
    key: &'static str,
    old: Option<OsString>,
}

impl EnvVarGuard {
    #[allow(dead_code)]
    pub fn set<V: AsRef<OsStr>>(key: &'static str, value: V) -> Self {
        let old = std::env::var_os(key);
        unsafe { std::env::set_var(key, value) };
        Self { key, old }
    }

    pub fn unset(key: &'static str) -> Self {
        let old = std::env::var_os(key);
        unsafe { std::env::remove_var(key) };
        Self { key, old }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        match self.old.as_ref() {
            Some(value) => unsafe { std::env::set_var(self.key, value) },
            None => unsafe { std::env::remove_var(self.key) },
        }
    }
}

#[cfg(unix)]
#[derive(Clone, Copy)]
pub enum DebugStatusBehavior {
    Success,
    Fail,
    FailWithSensitiveOutput,
}

#[cfg(unix)]
#[derive(Clone, Copy)]
pub enum WatcherKind {
    PlatformNative,
    #[allow(dead_code)]
    Eden,
}

#[cfg(unix)]
impl WatcherKind {
    fn as_str(self) -> &'static str {
        match self {
            WatcherKind::PlatformNative => {
                if cfg!(target_os = "macos") {
                    "fsevents"
                } else {
                    "inotify"
                }
            }
            WatcherKind::Eden => "eden",
        }
    }
}

pub fn temp_path(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "watchman-diag-test-{}-{}",
        std::process::id(),
        name
    ));
    let _ = fs::remove_dir_all(&path);
    let _ = fs::remove_file(&path);
    path
}

#[cfg(windows)]
pub fn named_pipe_path(name: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    PathBuf::from(format!(
        r"\\.\pipe\watchman-rs-test-{name}-{}-{id}",
        std::process::id()
    ))
}

#[cfg(unix)]
pub fn wait_for_socket(sock: &Path) {
    for _ in 0..400 {
        if sock.exists() {
            return;
        }
        thread::sleep(std::time::Duration::from_millis(25));
    }
    panic!("socket was not created: {}", sock.display());
}

#[cfg(unix)]
pub fn write_fake_watchman_cli(
    cli: &Path,
    sock: &Path,
    args_log: &Path,
    debug_status: DebugStatusBehavior,
) {
    let payload = serde_bser::ser::serialize(
        Vec::new(),
        serde_json::json!({"version":"<version>","sockname": sock}),
    )
    .unwrap();
    let debug_status_snippet = match debug_status {
        DebugStatusBehavior::Success => {
            "printf 'status: ok from fake cli\\nthreads: 2\\n'\nexit 0\n"
        }
        DebugStatusBehavior::Fail => "printf 'debug-status probe failed\\n' >&2\nexit 7\n",
        DebugStatusBehavior::FailWithSensitiveOutput => {
            "printf 'token=abc123\\nkeep=visible\\ncredentials: top-secret\\npath=/home/identifying-user/project\\n'\nprintf '{\"cookie\":\"crumb\",\"safe\":\"stderr ok\",\"path\":\"/srv/private/config.json\"}\\n' >&2\nexit 7\n"
        }
    };
    fs::write(
        cli,
        format!(
            "#!/bin/sh\nprintf '%s\n' \"$*\" >> \"{}\"\nif [ \"$1\" = \"--output-encoding\" ] && [ \"$2\" = \"bser-v2\" ] && [ \"$3\" = \"get-sockname\" ]; then\npython3 - <<'PY'\nimport sys\nsys.stdout.buffer.write(bytes.fromhex('{}'))\nPY\nexit 0\nfi\nif [ \"$1\" = \"--pretty\" ] && [ \"$2\" = \"debug-status\" ]; then\n{}fi\nprintf 'unexpected args: %s\\n' \"$*\" >&2\nexit 1\n",
            args_log.display(),
            bytes_to_hex(&payload),
            debug_status_snippet,
        ),
    )
    .unwrap();
    let mut perms = fs::metadata(cli).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(cli, perms).unwrap();
}

#[cfg(unix)]
pub fn spawn_server(
    sock: &Path,
    root: &Path,
    watcher: WatcherKind,
    expected_requests: usize,
) -> thread::JoinHandle<()> {
    let sock = sock.to_path_buf();
    let root = root.to_path_buf();
    thread::spawn(move || {
        let listener = UnixListener::bind(&sock).unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        for _ in 0..expected_requests {
            let mut buf = vec![0; 64 * 1024];
            let n = std::io::Read::read(&mut stream, &mut buf).unwrap();
            if n == 0 {
                break;
            }
            buf.truncate(n);
            let request: Vec<serde_bser::value::Value> = serde_bser::from_slice(&buf).unwrap();
            let command = match request.first() {
                Some(serde_bser::value::Value::ByteString(command)) => {
                    std::str::from_utf8(command.as_ref()).unwrap()
                }
                Some(serde_bser::value::Value::Utf8String(command)) => command.as_str(),
                other => panic!("unexpected request command: {other:?}"),
            };
            if command == "value-distinctions" {
                let envelope = value_distinctions_envelope();
                let bytes = serde_bser::ser::serialize(Vec::new(), &envelope).unwrap();
                std::io::Write::write_all(&mut stream, &bytes).unwrap();
                continue;
            }
            let envelopes = match command {
                "version" => vec![serde_json::json!({"version": "0.1.0"})],
                "watch-list" => vec![serde_json::json!({"version": "0.1.0", "roots": [root]})],
                "watch-project" => vec![serde_json::json!({
                    "version": "0.1.0",
                    "watch": root,
                    "watcher": watcher.as_str(),
                })],
                "get-config" => vec![serde_json::json!({
                    "version": "0.1.0",
                    "config": {"ignore_dirs": ["buck-out"]}
                })],
                "debug-get-subscriptions" => vec![serde_json::json!({
                    "version": "0.1.0",
                    "root": root,
                    "subscriptions": [{"name": "sub-main", "deferred": false}],
                    "unilateral_info": {"queued": 0}
                })],
                "debug-get-asserted-states" => vec![serde_json::json!({
                    "version": "0.1.0",
                    "root": root,
                    "states": ["busy"]
                })],
                "debug-contenthash" => vec![serde_json::json!({
                    "version": "0.1.0",
                    "items": 1,
                    "maxItems": 256,
                    "hits": 2,
                    "misses": 3,
                    "evictions": 0
                })],
                "debug-symlink-target-cache" => vec![serde_json::json!({
                    "version": "0.1.0",
                    "items": 0,
                    "maxItems": 256,
                    "hits": 0,
                    "misses": 1,
                    "evictions": 0
                })],
                "query" => vec![diag_query_result(&root)],
                other => panic!("unexpected request: {other}"),
            };
            for envelope in envelopes {
                match Encoding::BserV2 {
                    Encoding::Json => unreachable!(),
                    Encoding::BserV1 | Encoding::BserV2 => {
                        let bytes = serde_bser::ser::serialize(Vec::new(), &envelope).unwrap();
                        std::io::Write::write_all(&mut stream, &bytes).unwrap();
                    }
                }
            }
        }
    })
}

#[cfg(unix)]
fn value_distinctions_envelope() -> serde_bser::value::Value {
    use serde_bser::value::Value as BserValue;
    use std::collections::HashMap;

    let hello_bytes = BserValue::Array(
        b"hello"
            .iter()
            .map(|byte| BserValue::Integer(*byte as i64))
            .collect(),
    );
    BserValue::Object(HashMap::from([
        (
            "version".to_string(),
            BserValue::Utf8String("0.1.0".to_string()),
        ),
        (
            "metadata".to_string(),
            BserValue::Object(HashMap::from([
                (
                    "text".to_string(),
                    BserValue::Utf8String("hello".to_string()),
                ),
                (
                    "bytes".to_string(),
                    BserValue::ByteString(b"hello".to_vec().into()),
                ),
                (
                    "tag_shaped".to_string(),
                    BserValue::Object(HashMap::from([("$bytes".to_string(), hello_bytes)])),
                ),
                (
                    "\u{0}$bytes".to_string(),
                    BserValue::ByteString(b"raw".to_vec().into()),
                ),
            ])),
        ),
    ]))
}

#[cfg(unix)]
fn diag_query_result(root: &Path) -> serde_json::Value {
    let hello = query_file_entry(root, "hello.txt");
    let config = query_file_entry(root, ".watchmanconfig");

    serde_json::json!({
        "version": "0.1.0",
        "is_fresh_instance": true,
        "clock": "c:0:1",
        "files": [hello, config],
    })
}

#[cfg(unix)]
fn query_file_entry(root: &Path, name: &str) -> serde_json::Value {
    let metadata = fs::metadata(root.join(name)).unwrap();
    #[cfg(unix)]
    let inode = std::os::unix::fs::MetadataExt::ino(&metadata);
    #[cfg(not(unix))]
    let inode = 0;
    #[cfg(unix)]
    let mode = std::os::unix::fs::MetadataExt::mode(&metadata) as u64;
    #[cfg(not(unix))]
    let mode = 0;
    #[cfg(unix)]
    let mtime = std::os::unix::fs::MetadataExt::mtime(&metadata);
    #[cfg(not(unix))]
    let mtime = 0;

    serde_json::json!({
        "name": name,
        "mode": mode,
        "size": metadata.len(),
        "mtime": mtime,
        "oclock": "c:0:1",
        "ino": inode,
    })
}

#[cfg(unix)]
fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(&mut out, "{:02x}", b);
    }
    out
}

// Independent BSER frame reader used by raw process-level tests. It is
// intentionally a separate implementation from the crate decoder.
#[cfg(unix)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IndependentBserStringKind {
    Byte,
    Utf8,
}

#[cfg(unix)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IndependentBserString {
    pub kind: IndependentBserStringKind,
    pub bytes: Vec<u8>,
}

#[cfg(unix)]
#[derive(Clone, Debug, PartialEq)]
pub enum IndependentBserValue {
    Array(Vec<IndependentBserValue>),
    Object(Vec<(IndependentBserString, IndependentBserValue)>),
    String(IndependentBserString),
    Integer(i64),
    Real(f64),
    Bool(bool),
    Null,
}

#[cfg(unix)]
impl IndependentBserValue {
    pub fn object_field(&self, name: &[u8]) -> Option<&Self> {
        let Self::Object(entries) = self else {
            return None;
        };
        entries
            .iter()
            .find(|(key, _)| key.bytes == name)
            .map(|(_, value)| value)
    }

    pub fn as_array(&self) -> Option<&[Self]> {
        match self {
            Self::Array(values) => Some(values),
            _ => None,
        }
    }

    pub fn string(&self) -> Option<&IndependentBserString> {
        match self {
            Self::String(value) => Some(value),
            _ => None,
        }
    }

    pub fn as_integer(&self) -> Option<i64> {
        match self {
            Self::Integer(value) => Some(*value),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(*value),
            _ => None,
        }
    }

    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::String(value) => std::str::from_utf8(&value.bytes).ok(),
            _ => None,
        }
    }

    pub fn value_string_kinds(&self, kinds: &mut Vec<IndependentBserStringKind>) {
        match self {
            Self::Array(values) => {
                for value in values {
                    value.value_string_kinds(kinds);
                }
            }
            Self::Object(entries) => {
                for (_, value) in entries {
                    value.value_string_kinds(kinds);
                }
            }
            Self::String(value) => kinds.push(value.kind),
            Self::Integer(_) | Self::Real(_) | Self::Bool(_) | Self::Null => {}
        }
    }

    pub fn object_key_kinds(&self, kinds: &mut Vec<IndependentBserStringKind>) {
        match self {
            Self::Array(values) => {
                for value in values {
                    value.object_key_kinds(kinds);
                }
            }
            Self::Object(entries) => {
                for (key, value) in entries {
                    kinds.push(key.kind);
                    value.object_key_kinds(kinds);
                }
            }
            Self::String(_) | Self::Integer(_) | Self::Real(_) | Self::Bool(_) | Self::Null => {}
        }
    }
}

#[cfg(unix)]
pub struct IndependentBserFrame {
    pub version: u8,
    pub capabilities: u32,
    pub value: IndependentBserValue,
}

#[cfg(unix)]
pub fn decode_v2_frame(frame: &[u8]) -> IndependentBserFrame {
    let (version, capabilities, value) = decode_independent_bser_frame(frame).unwrap();
    assert_eq!(version, 2);
    IndependentBserFrame {
        version,
        capabilities,
        value,
    }
}

#[cfg(unix)]
pub fn expected_normal_string_kind(capabilities: u32) -> IndependentBserStringKind {
    if capabilities & 1 != 0 {
        IndependentBserStringKind::Byte
    } else {
        IndependentBserStringKind::Utf8
    }
}

#[cfg(unix)]
pub fn expected_error_string_kind(capabilities: u32) -> IndependentBserStringKind {
    if capabilities & 3 != 0 {
        IndependentBserStringKind::Byte
    } else {
        IndependentBserStringKind::Utf8
    }
}

#[cfg(unix)]
pub fn assert_v2_header_and_string_contract(
    frame: &IndependentBserFrame,
    capabilities: u32,
    expected_value_kind: IndependentBserStringKind,
) {
    assert_eq!(frame.version, 2);
    assert_eq!(frame.capabilities, capabilities);

    let mut value_kinds = Vec::new();
    frame.value.value_string_kinds(&mut value_kinds);
    assert!(
        !value_kinds.is_empty(),
        "response should contain a string value"
    );
    assert!(
        value_kinds.iter().all(|kind| *kind == expected_value_kind),
        "unexpected value string kinds: {value_kinds:?}"
    );

    let mut key_kinds = Vec::new();
    frame.value.object_key_kinds(&mut key_kinds);
    assert!(
        key_kinds
            .iter()
            .all(|kind| *kind == IndependentBserStringKind::Byte),
        "object keys must remain byte strings: {key_kinds:?}"
    );
}

#[cfg(unix)]
pub fn decode_independent_bser_frame(
    frame: &[u8],
) -> Result<(u8, u32, IndependentBserValue), String> {
    let version = match frame.get(..2) {
        Some([0, 1]) => 1,
        Some([0, 2]) => 2,
        Some(header) => return Err(format!("unsupported BSER header: {header:?}")),
        None => return Err("BSER frame is shorter than its magic header".to_string()),
    };
    let (capabilities, length_offset) = if version == 2 {
        let bytes = frame
            .get(2..6)
            .ok_or_else(|| "BSER v2 frame is missing capabilities".to_string())?;
        (u32::from_le_bytes(bytes.try_into().unwrap()), 6)
    } else {
        (0, 2)
    };

    let mut cursor = length_offset;
    let payload_len = read_independent_wire_int(frame, &mut cursor)?;
    let payload_len = usize::try_from(payload_len)
        .map_err(|_| "BSER frame has a negative or overflowing payload length".to_string())?;
    let payload_end = cursor
        .checked_add(payload_len)
        .ok_or_else(|| "BSER frame payload length overflows usize".to_string())?;
    if payload_end != frame.len() {
        return Err(format!(
            "BSER frame length declares {payload_end} bytes but contains {}",
            frame.len()
        ));
    }

    let mut value_cursor = cursor;
    let value = read_independent_value(frame, &mut value_cursor, version == 2)?;
    if value_cursor != payload_end {
        return Err(format!(
            "BSER value ended at {value_cursor}, expected {payload_end}"
        ));
    }
    Ok((version, capabilities, value))
}

#[cfg(unix)]
fn read_independent_value(
    data: &[u8],
    cursor: &mut usize,
    allow_utf8: bool,
) -> Result<IndependentBserValue, String> {
    let opcode = take_independent_bytes(data, cursor, 1)?[0];
    match opcode {
        0x00 => {
            let count = read_independent_count(data, cursor, "array")?;
            let mut values = Vec::new();
            for _ in 0..count {
                values.push(read_independent_value(data, cursor, allow_utf8)?);
            }
            Ok(IndependentBserValue::Array(values))
        }
        0x01 => {
            let count = read_independent_count(data, cursor, "object")?;
            let mut entries = Vec::new();
            for _ in 0..count {
                let key = read_independent_string(data, cursor, allow_utf8, "object key")?;
                let value = read_independent_value(data, cursor, allow_utf8)?;
                entries.push((key, value));
            }
            Ok(IndependentBserValue::Object(entries))
        }
        0x02 => Ok(IndependentBserValue::String(read_independent_string_body(
            data,
            cursor,
            IndependentBserStringKind::Byte,
            "byte string",
        )?)),
        0x03..=0x06 => Ok(IndependentBserValue::Integer(
            read_independent_integer_body(data, cursor, opcode)?,
        )),
        0x07 => {
            let bytes = take_independent_bytes(data, cursor, 8)?;
            let value = f64::from_le_bytes(bytes.try_into().unwrap());
            if !value.is_finite() {
                return Err("BSER real value is not finite".to_string());
            }
            Ok(IndependentBserValue::Real(value))
        }
        0x08 => Ok(IndependentBserValue::Bool(true)),
        0x09 => Ok(IndependentBserValue::Bool(false)),
        0x0a => Ok(IndependentBserValue::Null),
        0x0d if allow_utf8 => Ok(IndependentBserValue::String(read_independent_string_body(
            data,
            cursor,
            IndependentBserStringKind::Utf8,
            "UTF-8 string",
        )?)),
        0x0d => Err("BSER v1 does not allow Unicode-string opcodes".to_string()),
        opcode => Err(format!("unsupported BSER opcode {opcode:#x}")),
    }
}

#[cfg(unix)]
fn read_independent_string(
    data: &[u8],
    cursor: &mut usize,
    allow_utf8: bool,
    label: &str,
) -> Result<IndependentBserString, String> {
    let opcode = take_independent_bytes(data, cursor, 1)?[0];
    let kind = match opcode {
        0x02 => IndependentBserStringKind::Byte,
        0x0d if allow_utf8 => IndependentBserStringKind::Utf8,
        0x0d => return Err("BSER v1 does not allow Unicode-string opcodes".to_string()),
        opcode => return Err(format!("{label} has invalid BSER opcode {opcode:#x}")),
    };
    read_independent_string_body(data, cursor, kind, label)
}

#[cfg(unix)]
fn read_independent_string_body(
    data: &[u8],
    cursor: &mut usize,
    kind: IndependentBserStringKind,
    label: &str,
) -> Result<IndependentBserString, String> {
    let length = read_independent_count(data, cursor, label)?;
    let bytes = take_independent_bytes(data, cursor, length)?.to_vec();
    if kind == IndependentBserStringKind::Utf8 && std::str::from_utf8(&bytes).is_err() {
        return Err(format!("{label} is not valid UTF-8"));
    }
    Ok(IndependentBserString { kind, bytes })
}

#[cfg(unix)]
fn read_independent_count(data: &[u8], cursor: &mut usize, label: &str) -> Result<usize, String> {
    let value = read_independent_wire_int(data, cursor)?;
    usize::try_from(value).map_err(|_| format!("{label} has a negative or overflowing length"))
}

#[cfg(unix)]
fn read_independent_integer_body(
    data: &[u8],
    cursor: &mut usize,
    opcode: u8,
) -> Result<i64, String> {
    let width = match opcode {
        0x03 => 1,
        0x04 => 2,
        0x05 => 4,
        0x06 => 8,
        _ => return Err(format!("invalid integer opcode {opcode:#x}")),
    };
    let bytes = take_independent_bytes(data, cursor, width)?;
    Ok(match opcode {
        0x03 => i8::from_le_bytes([bytes[0]]) as i64,
        0x04 => i16::from_le_bytes(bytes.try_into().unwrap()) as i64,
        0x05 => i32::from_le_bytes(bytes.try_into().unwrap()) as i64,
        0x06 => i64::from_le_bytes(bytes.try_into().unwrap()),
        _ => unreachable!(),
    })
}

#[cfg(unix)]
fn read_independent_wire_int(data: &[u8], cursor: &mut usize) -> Result<i64, String> {
    let opcode = take_independent_bytes(data, cursor, 1)?[0];
    read_independent_integer_body(data, cursor, opcode)
}

#[cfg(unix)]
fn take_independent_bytes<'a>(
    data: &'a [u8],
    cursor: &mut usize,
    length: usize,
) -> Result<&'a [u8], String> {
    let end = cursor
        .checked_add(length)
        .ok_or_else(|| "BSER value offset overflows usize".to_string())?;
    let bytes = data
        .get(*cursor..end)
        .ok_or_else(|| "BSER value is truncated".to_string())?;
    *cursor = end;
    Ok(bytes)
}
