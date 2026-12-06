/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! This module defines the request and response PDU types used by the
//! watchman protocol.

use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;
use serde::Serializer;
use serde_bser::value::Value;

use crate::expr::Expr;

#[derive(Deserialize, Debug)]
pub struct GetVersionResponse {
    pub version: String,
    pub buildinfo: Option<String>,
}

#[derive(Deserialize, Debug)]
pub struct WatchListResponse {
    pub roots: Vec<PathBuf>,
}

#[derive(Deserialize, Debug)]
pub struct GetSockNameResponse {
    pub version: String,
    pub unix_domain: Option<PathBuf>,
    pub sockname: Option<PathBuf>,
    pub error: Option<String>,
}

#[derive(Deserialize, Debug)]
pub struct ClockResponse {
    pub version: String,
    pub clock: ClockSpec,
}

#[derive(Serialize, Debug)]
pub struct ClockRequest(pub &'static str, pub PathBuf, pub ClockRequestParams);

/// The server synchronizes a `clock` request only when `sync_timeout` is
/// present, so it is the disabled form that is omitted.
#[derive(Serialize, Debug)]
pub struct ClockRequestParams {
    #[serde(skip_serializing_if = "SyncTimeout::is_disabled", default)]
    pub sync_timeout: SyncTimeout,
}

#[derive(Serialize, Debug)]
pub struct GetConfigRequest(pub &'static str, pub PathBuf);

/// An incomplete, but typed, representation of the Watchman config file,
/// which usually lives in /etc/watchman.json.
#[derive(Deserialize, Debug)]
pub struct WatchmanConfig {
    pub ignore_dirs: Option<Vec<PathBuf>>,
    pub ignore_globs: Option<Vec<String>>,
}

#[derive(Deserialize, Debug)]
pub struct GetConfigResponse {
    pub version: String,
    pub config: WatchmanConfig,
}

/// Parameters used by `state-enter` and `state-leave` commands.
#[derive(Serialize, Debug)]
pub struct StateEnterLeaveParams<'a> {
    /// The name of the state being asserted
    pub name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
    #[serde(skip_serializing_if = "SyncTimeout::is_default")]
    pub sync_timeout: SyncTimeout,
}

/// You should use `Client::state_enter` or `Client::state_leave` rather than
/// directly constructing this type.
#[derive(Serialize, Debug)]
pub struct StateEnterLeaveRequest<'a>(pub &'static str, pub PathBuf, pub StateEnterLeaveParams<'a>);

#[derive(Deserialize, Debug)]
pub struct StateEnterLeaveResponse {
    /// The watchman server version
    pub version: String,
}

/// You should use `Client::resolve_root` rather than directly constructing
/// this type.
#[derive(Serialize, Debug)]
pub struct WatchProjectRequest(pub &'static str, pub PathBuf);

#[derive(Deserialize, Debug)]
pub struct WatchProjectResponse {
    /// The watchman server version
    pub version: String,
    /// The path relative to the root of the project; if not none,
    /// this must be passed to QueryRequestCommon::relative_root
    pub relative_path: Option<PathBuf>,
    /// The root of the watched project
    pub watch: PathBuf,
    /// The watcher that the server is using to monitor this path
    pub watcher: String,
}

/// When using the `path` generator, this specifies a path to be
/// examined.
/// <https://facebook.github.io/watchman/docs/file-query.html#path-generator>
#[derive(Serialize, Clone, Debug)]
#[serde(untagged)]
pub enum PathGeneratorElement {
    RecursivePath(PathBuf),
    ConstrainedDepth { path: PathBuf, depth: i64 },
}

#[derive(Serialize, Clone, Debug)]
pub struct QueryRequest(pub &'static str, pub PathBuf, pub QueryRequestCommon);

/// The server default for the cookie synchronization timeout, in milliseconds.
/// A request omits `sync_timeout` when it is `SyncTimeout::Default`, so this
/// must equal the value the server assumes in that case.
pub const DEFAULT_SYNC_TIMEOUT_MS: u64 = 60_000;

fn duration_to_millis(duration: std::time::Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

#[derive(Serialize, Clone, Debug)]
#[serde(into = "i64")]
pub struct SettleDurationMs(pub std::time::Duration);

impl From<SettleDurationMs> for i64 {
    fn from(val: SettleDurationMs) -> Self {
        duration_to_millis(val.0)
    }
}

#[derive(Serialize, Clone, Debug, Default)]
#[serde(into = "i64")]
pub enum SyncTimeout {
    /// Use the default cookie synchronization timeout
    #[default]
    Default,
    /// Disable the use of a sync cookie.
    /// This can save ~15ms of latency, but may result in
    /// results from an outdated view of the filesystem.
    /// It is safe to use after you have performed a synchronized
    /// query or clock call, so that you can guarantee that the
    /// server is at least as current as the time that you started
    /// your processing.
    DisableCookie,
    /// Specify a timeout for the sync cookie.  You should not
    /// need to override the default value in most cases.
    /// Note that the server has millisecond level granularity
    /// for the timeout.
    Duration(std::time::Duration),
}

impl SyncTimeout {
    fn is_default(&self) -> bool {
        matches!(self, Self::Default)
    }

    fn is_disabled(&self) -> bool {
        matches!(self, Self::DisableCookie)
    }
}

impl From<std::time::Duration> for SyncTimeout {
    fn from(duration: std::time::Duration) -> Self {
        let millis = duration.as_millis();
        if millis == 0 {
            Self::DisableCookie
        } else {
            Self::Duration(duration)
        }
    }
}

impl From<SyncTimeout> for i64 {
    fn from(val: SyncTimeout) -> Self {
        match val {
            SyncTimeout::Default => {
                duration_to_millis(std::time::Duration::from_millis(DEFAULT_SYNC_TIMEOUT_MS))
            }
            SyncTimeout::DisableCookie => 0,
            SyncTimeout::Duration(d) => duration_to_millis(d),
        }
    }
}

#[derive(Serialize, Default, Clone, Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is a distinct Watchman query field"
)]
pub struct QueryRequestCommon {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub glob: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub glob_noescape: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub glob_includedotfiles: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<Vec<PathGeneratorElement>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suffix: Option<Vec<PathBuf>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<Clock>,
    /// Replaced by [`Client::query`](crate::Client::query) or
    /// [`Client::subscribe`](crate::Client::subscribe) with the resolved
    /// root's relative path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relative_root: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expression: Option<Expr>,
    /// Replaced by [`Client::query`](crate::Client::query) or
    /// [`Client::subscribe`](crate::Client::subscribe) with the field list of
    /// the requested result type.
    pub fields: Vec<&'static str>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub empty_on_fresh_instance: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub omit_changed_files: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fail_if_no_saved_state: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub case_sensitive: bool,
    #[serde(skip_serializing_if = "SyncTimeout::is_default", default)]
    pub sync_timeout: SyncTimeout,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub settle_period: Option<SettleDurationMs>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub settle_timeout: Option<SettleDurationMs>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dedup_results: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lock_timeout: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub always_include_directories: bool,
}

#[derive(Deserialize, Clone, Debug)]
pub struct QueryDebugInfo {
    pub cookie_files: Option<Vec<PathBuf>>,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(bound(deserialize = "F: Deserialize<'de>"))]
pub struct QueryResult<F>
where
    F: std::fmt::Debug + Clone,
{
    pub version: String,
    #[serde(default)]
    pub is_fresh_instance: bool,
    #[serde(default)]
    pub files: Option<Vec<F>>,
    pub clock: Clock,
    #[serde(rename = "state-enter")]
    #[doc(hidden)]
    pub state_enter: Option<String>,
    #[serde(rename = "state-leave")]
    #[doc(hidden)]
    pub state_leave: Option<String>,
    #[serde(rename = "metadata")]
    pub state_metadata: Option<Value>,
    #[serde(rename = "saved-state-info")]
    pub saved_state_info: Option<Value>,
    pub debug: Option<QueryDebugInfo>,
}

#[derive(Serialize, Default, Clone, Debug)]
pub struct SubscribeRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<Clock>,
    /// Replaced by [`Client::query`](crate::Client::query) or
    /// [`Client::subscribe`](crate::Client::subscribe) with the resolved
    /// root's relative path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relative_root: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expression: Option<Expr>,
    /// Replaced by [`Client::query`](crate::Client::query) or
    /// [`Client::subscribe`](crate::Client::subscribe) with the field list of
    /// the requested result type.
    pub fields: Vec<&'static str>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub empty_on_fresh_instance: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub case_sensitive: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub defer_vcs: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub defer: Vec<&'static str>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub drop: Vec<&'static str>,
}

#[derive(Serialize, Clone, Debug)]
pub struct SubscribeCommand(
    pub &'static str,
    pub PathBuf,
    pub String,
    pub SubscribeRequest,
);

#[derive(Deserialize, Debug)]
pub struct SubscribeResponse {
    pub version: String,
    #[expect(unused)]
    subscribe: String,
    pub clock: Clock,
    #[serde(default, rename = "asserted-states")]
    pub asserted_states: Vec<String>,
    #[serde(rename = "saved-state-info")]
    pub saved_state_info: Option<Value>,
}

#[derive(Deserialize, Serialize, Default, Clone, Debug)]
pub struct TriggerRequest {
    pub name: String,
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub append_files: bool,
    #[serde(skip_serializing_if = "Option::is_none", skip_deserializing)]
    pub expression: Option<Expr>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "TriggerStdinConfig::serialize",
        skip_deserializing
    )]
    pub stdin: Option<TriggerStdinConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stdout: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stderr: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_files_stdin: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chdir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relative_root: Option<PathBuf>,
}

/// Wire value of a trigger's `stdin` that connects it to `/dev/null`.
pub const TRIGGER_STDIN_DEV_NULL: &str = "/dev/null";
/// Wire value of a trigger's `stdin` that feeds it one file name per line.
pub const TRIGGER_STDIN_NAME_PER_LINE: &str = "NAME_PER_LINE";

#[derive(Clone, Debug, Default)]
pub enum TriggerStdinConfig {
    #[default]
    DevNull,
    FieldNames(Vec<String>),
    NamePerLine,
}

impl TriggerStdinConfig {
    #[expect(clippy::ref_option, reason = "serde's serialize_with signature")]
    fn serialize<S>(this: &Option<Self>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match this {
            Some(Self::DevNull) => serializer.serialize_str(TRIGGER_STDIN_DEV_NULL),
            Some(Self::FieldNames(names)) => serializer.collect_seq(names.iter()),
            Some(Self::NamePerLine) => serializer.serialize_str(TRIGGER_STDIN_NAME_PER_LINE),
            None => serializer.serialize_none(),
        }
    }
}

#[derive(Serialize, Clone, Debug)]
pub struct TriggerCommand(pub &'static str, pub PathBuf, pub TriggerRequest);

#[derive(Deserialize, Debug)]
pub struct TriggerResponse {
    pub version: String,
    pub disposition: String,
    pub triggerid: String,
}

#[derive(Serialize, Clone, Debug)]
pub struct TriggerDelCommand(pub &'static str, pub PathBuf, pub String);

#[derive(Deserialize, Debug)]
pub struct TriggerDelResponse {
    pub version: String,
    pub deleted: bool,
    pub trigger: String,
}

#[derive(Serialize, Clone, Debug)]
pub struct TriggerListCommand(pub &'static str, pub PathBuf);

#[derive(Deserialize, Debug)]
pub struct TriggerListResponse {
    pub version: String,
    pub triggers: Vec<TriggerRequest>,
}

#[derive(Serialize, Debug)]
pub struct Unsubscribe(pub &'static str, pub PathBuf, pub String);

#[derive(Deserialize, Debug)]
pub struct UnsubscribeResponse {
    pub version: String,
    pub unsubscribe: String,
}

#[derive(Serialize, Debug)]
pub struct GetAssertedStatesRequest(pub &'static str, pub PathBuf);

#[derive(Deserialize, Debug)]
pub struct State {
    pub name: String,
    pub state: String,
}

#[derive(Deserialize, Debug)]
pub struct GetAssertedStatesResponse {
    pub version: String,
    pub root: String,
    pub states: Vec<State>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(untagged)]
pub enum Clock {
    Spec(ClockSpec),
    ScmAware(FatClockData),
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(untagged)]
pub enum ClockSpec {
    StringClock(String),
    UnixTimestamp(i64),
}

impl Default for ClockSpec {
    fn default() -> Self {
        Self::null()
    }
}

impl ClockSpec {
    pub fn null() -> Self {
        Self::StringClock("c:0:0".to_string())
    }
}

impl From<ClockSpec> for Value {
    fn from(val: ClockSpec) -> Self {
        match val {
            ClockSpec::StringClock(st) => Value::Utf8String(st),
            ClockSpec::UnixTimestamp(ts) => Value::Integer(ts),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct FatClockData {
    pub clock: ClockSpec,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scm: Option<ScmAwareClockData>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ScmAwareClockData {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mergebase: Option<String>,
    #[serde(rename = "mergebase-with")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mergebase_with: Option<String>,
    #[serde(rename = "saved-state")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved_state: Option<SavedStateClockData>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct SavedStateClockData {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage: Option<String>,
    #[serde(rename = "commit-id")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config: Option<Value>,
}

pub use crate::fields::{ContentSha1Hex, FileType};

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use serde_bser::value::Value;

    use super::*;
    use crate::fields::{FileTypeField, NameField};
    fn convert_bser_value<T>(input: Value) -> T
    where
        T: serde::de::DeserializeOwned,
    {
        let binary = serde_bser::serialize(Vec::new(), input).unwrap();
        serde_bser::from_slice(&binary).unwrap()
    }

    #[test]
    fn test_content_sha1hex_hash() {
        let value: ContentSha1Hex =
            convert_bser_value("e820c2c600a36f05ba905cf1bf32c4834e804e22".into());
        assert_eq!(
            value,
            ContentSha1Hex::Hash("e820c2c600a36f05ba905cf1bf32c4834e804e22".into())
        );
    }

    #[test]
    fn test_content_sha1hex_error() {
        let mut error_obj: HashMap<String, Value> = HashMap::new();
        error_obj.insert("error".to_string(), "out of cookies".into());

        let value: ContentSha1Hex = convert_bser_value(error_obj.into());
        assert_eq!(
            value,
            ContentSha1Hex::Error {
                error: "out of cookies".into()
            }
        );
    }

    #[test]
    fn test_content_sha1hex_none() {
        let value: ContentSha1Hex = convert_bser_value(Value::Null);
        assert_eq!(value, ContentSha1Hex::None);
    }

    #[test]
    fn file_type_codes_round_trip_and_display() {
        for (code, expected) in [
            ("b", FileType::BlockSpecial),
            ("c", FileType::CharSpecial),
            ("d", FileType::Directory),
            ("f", FileType::Regular),
            ("p", FileType::Fifo),
            ("l", FileType::Symlink),
            ("s", FileType::Socket),
            ("D", FileType::SolarisDoor),
            ("?", FileType::Unknown),
        ] {
            let file_type: FileType = convert_bser_value(code.into());
            assert_eq!(file_type, expected);
            assert_eq!(file_type.to_string(), code);
            let encoded = serde_bser::serialize(Vec::new(), file_type).unwrap();
            let round_trip: String = serde_bser::from_slice(&encoded).unwrap();
            assert_eq!(round_trip, code);
        }
    }

    crate::query_result_type! {
        struct NameAndType {
            name: NameField,
            kind: FileTypeField,
        }
    }

    fn file_codes(rows: Vec<NameAndType>) -> Vec<(String, String)> {
        rows.into_iter()
            .map(|row| {
                let name = row.name.into_inner().display().to_string();
                (name, row.kind.into_inner().to_string())
            })
            .collect()
    }

    #[test]
    fn file_type_decodes_from_v1_byte_string_objects() {
        let row = HashMap::from([
            ("name", Value::ByteString("a".into())),
            ("type", Value::ByteString("f".into())),
        ]);
        let frame = serde_bser::serialize_v1(Vec::new(), vec![row]).unwrap();
        let rows: Vec<NameAndType> = serde_bser::from_slice(&frame).unwrap();
        assert_eq!(file_codes(rows), [("a".to_string(), "f".to_string())]);
    }

    #[test]
    fn file_type_decodes_from_byte_string_template_rows() {
        // Template with keys "name" and "type" and two rows of byte strings.
        let mut payload = b"\x0b\x00\x03\x02\x02\x03\x04name\x02\x03\x04type\x03\x02".to_vec();
        payload.extend_from_slice(b"\x02\x03\x01a\x02\x03\x01f\x02\x03\x02bc\x02\x03\x01d");
        let mut frame = b"\x00\x02\x00\x00\x00\x00\x03".to_vec();
        frame.push(u8::try_from(payload.len()).unwrap());
        frame.extend_from_slice(&payload);

        let rows: Vec<NameAndType> = serde_bser::from_slice(&frame).unwrap();
        assert_eq!(
            file_codes(rows),
            [
                ("a".to_string(), "f".to_string()),
                ("bc".to_string(), "d".to_string())
            ]
        );
    }

    #[test]
    fn unknown_file_type_is_a_deserialize_error() {
        let encoded = serde_bser::serialize(Vec::new(), "x").unwrap();
        assert!(serde_bser::from_slice::<FileType>(&encoded).is_err());
    }

    #[test]
    fn sync_timeout_durations_convert_to_saturating_milliseconds() {
        let millis = |duration| i64::from(SyncTimeout::Duration(duration));
        assert_eq!(millis(std::time::Duration::from_millis(250)), 250);
        assert_eq!(millis(std::time::Duration::MAX), i64::MAX);
    }
}
