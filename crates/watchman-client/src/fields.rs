/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Defines the fields used in the query result structs

// don't show deprecation warnings about NewField when we build this file
#![allow(deprecated)]

use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_bser::bytestring::ByteString;

use crate::pdu::ClockSpec;

#[doc(hidden)]
pub trait QueryFieldName {
    fn field_name() -> &'static str;
}

#[doc(hidden)]
pub trait QueryFieldList {
    fn field_list() -> Vec<&'static str>;
}

/// Defines one struct per query field, plus a test-only table of every field
/// name.
macro_rules! define_fields {(
    $(
        $(#[$meta:meta])*
        $tyname:ident, $ty:ty, $field_name:literal;
    )*
) => {
    $(
        #[derive(Deserialize, Clone, Debug)]
        $(#[$meta])*
        pub struct $tyname {
            #[serde(rename = $field_name)]
            val: $ty,
        }

        impl QueryFieldName for $tyname {
            fn field_name() -> &'static str {
                $field_name
            }
        }

        impl $tyname {
            /// Fields should only be consumed when constructed via a QueryResult.
            /// This constructor is provided for users to easily mock out
            /// QueryResult objects in tests.
            pub fn new(val: $ty) -> Self {
                $tyname { val }
            }

            pub fn into_inner(self) -> $ty {
                self.val
            }
        }

        impl std::ops::Deref for $tyname {
            type Target = $ty;
            fn deref(&self) -> &Self::Target {
                &self.val
            }
        }

        impl std::ops::DerefMut for $tyname {
            fn deref_mut(&mut self) -> &mut Self::Target {
                &mut self.val
            }
        }
    )*

    #[cfg(test)]
    const FIELD_NAMES: &[&str] = &[$($field_name),*];
};}

#[derive(Deserialize, Debug, Clone, PartialEq)]
#[serde(untagged)]
pub enum ContentSha1Hex {
    Hash(String),
    Error { error: String },
    None,
}

/// Encodes the file type field returned in query results and
/// specified in expression terms.
///
/// <https://facebook.github.io/watchman/docs/expr/type.html>
///
/// Use this in your query file struct like this:
///
/// ```
/// use serde::Deserialize;
/// use watchman_client::prelude::*;
/// #[derive(Deserialize, Debug, Clone)]
/// struct NameAndType {
///     name: std::path::PathBuf,
///     #[serde(rename = "type")]
///     file_type: FileType,
/// }
/// ```
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(try_from = "String", into = "String")]
pub enum FileType {
    BlockSpecial,
    CharSpecial,
    Directory,
    Regular,
    Fifo,
    Symlink,
    Socket,
    SolarisDoor,
    Unknown,
}

impl fmt::Display for FileType {
    fn fmt(&self, f: &mut fmt::Formatter) -> Result<(), fmt::Error> {
        f.write_str(match self {
            Self::BlockSpecial => "b",
            Self::CharSpecial => "c",
            Self::Directory => "d",
            Self::Regular => "f",
            Self::Fifo => "p",
            Self::Symlink => "l",
            Self::Socket => "s",
            Self::SolarisDoor => "D",
            Self::Unknown => "?",
        })
    }
}

impl TryFrom<String> for FileType {
    type Error = String;

    fn try_from(code: String) -> Result<Self, String> {
        Ok(match code.as_str() {
            "b" => Self::BlockSpecial,
            "c" => Self::CharSpecial,
            "d" => Self::Directory,
            "f" => Self::Regular,
            "p" => Self::Fifo,
            "l" => Self::Symlink,
            "s" => Self::Socket,
            "D" => Self::SolarisDoor,
            "?" => Self::Unknown,
            _ => return Err(format!("unknown Watchman file type {code:?}")),
        })
    }
}

impl From<FileType> for String {
    fn from(file_type: FileType) -> Self {
        file_type.to_string()
    }
}

define_fields! {
    /// The field corresponding to the `name` of the file.
    NameField,
    PathBuf,
    "name";

    /// Like NameField but does not assume UTF-8.
    BytesNameField,
    ByteString,
    "name";

    /// The field corresponding to the `exists` status of the file
    ExistsField,
    bool,
    "exists";

    /// The field corresponding to the `cclock` field.
    /// the cclock is the created clock; the clock value when we first observed the file,
    /// or the clock value when it last switched from !exists to exists.
    CreatedClockField,
    ClockSpec,
    "cclock";

    /// The field corresponding to the `oclock` field.
    /// the oclock is the observed clock; the clock value where we last observed some
    /// change in this file or its metadata.
    ObservedClockField,
    ClockSpec,
    "oclock";

    /// The field corresponding to the `content.sha1hex` field.
    /// For regular files this evaluates to the sha1 hash of the
    /// file contents.
    ContentSha1HexField,
    ContentSha1Hex,
    "content.sha1hex";

    /// The field corresponding to the `ctime` field.
    /// ctime is the last inode change time measured in integer seconds since the
    /// unix epoch.
    CTimeField,
    i64,
    "ctime";

    /// The field corresponding to the `ctime_f` field.
    /// ctime is the last inode change time measured in floating point seconds
    /// (including the fractional portion) since the unix epoch.
    CTimeAsFloatField,
    f32,
    "ctime_f";

    /// The field corresponding to the `ctime_ms` field.
    /// ctime is the last inode change time measured in integer milliseconds
    /// since the unix epoch.
    CTimeInMillisecondsField,
    i64,
    "ctime_ms";

    /// The field corresponding to the `ctime_us` field.
    /// ctime is the last inode change time measured in integer microseconds
    /// since the unix epoch.
    CTimeInMicrosecondsField,
    i64,
    "ctime_us";

    /// The field corresponding to the `ctime_ns` field.
    /// ctime is the last inode change time measured in integer nanoseconds
    /// since the unix epoch.
    CTimeInNanosecondsField,
    i64,
    "ctime_ns";

    /// The field corresponding to the `mtime` field.
    /// mtime is the last modified time measured in integer seconds
    /// since the unix epoch.
    MTimeField,
    i64,
    "mtime";

    /// The field corresponding to the `mtime_f` field.
    /// mtime is the last modified time measured in floating point seconds
    /// (including the fractional portion) since the unix epoch.
    MTimeAsFloatField,
    f32,
    "mtime_f";

    /// The field corresponding to the `mtime_ms` field.
    /// mtime is the last modified time measured in integer milliseconds
    /// since the unix epoch.
    MTimeInMillisecondsField,
    i64,
    "mtime_ms";

    /// The field corresponding to the `mtime_us` field.
    /// mtime is the last modified time measured in integer microseconds
    /// since the unix epoch.
    MTimeInMicrosecondsField,
    i64,
    "mtime_us";

    /// The field corresponding to the `mtime_ns` field.
    /// mtime is the last modified time measured in integer nanoseconds
    /// since the unix epoch.
    MTimeInNanosecondsField,
    i64,
    "mtime_ns";

    /// The field corresponding to the `atime` field.
    /// atime is the last access time measured in integer seconds
    /// since the unix epoch.
    ATimeField,
    i64,
    "atime";

    /// The field corresponding to the `atime_ms` field.
    /// atime is the last access time measured in integer milliseconds
    /// since the unix epoch.
    ATimeInMillisecondsField,
    i64,
    "atime_ms";

    /// The field corresponding to the `atime_us` field.
    /// atime is the last access time measured in integer microseconds
    /// since the unix epoch.
    ATimeInMicrosecondsField,
    i64,
    "atime_us";

    /// The field corresponding to the `atime_ns` field.
    /// atime is the last access time measured in integer nanoseconds
    /// since the unix epoch.
    ATimeInNanosecondsField,
    i64,
    "atime_ns";

    /// The field corresponding to the `size` field.
    /// This represents the size of the file in bytes.
    SizeField,
    u64,
    "size";

    /// The field corresponding to the `mode` field.
    /// This encodes the full file type and permission bits.
    /// Note that most programs and users are more comfortable with
    /// this value when printed in octal.
    /// It is recommended to use `FileTypeField` if all you need is the
    /// file type and not the permission bits, as it is cheaper to
    /// determine just the type in a virtualized filesystem.
    ModeAndPermissionsField,
    u64,
    "mode";

    /// The field corresponding to the `uid` field.
    /// The uid field is the owning uid expressed as an integer.
    /// This field is not meaningful on Windows.
    OwnerUidField,
    u32,
    "uid";

    /// The field corresponding to the `gid` field.
    /// The gid field is the owning gid expressed as an integer.
    /// This field is not meaningful on Windows.
    OwnerGidField,
    u32,
    "gid";

    /// The field corresponding to the `ino` field.
    /// The ino field is the inode number expressed as an integer.
    /// This field is not meaningful on Windows.
    InodeNumberField,
    u64,
    "ino";

    /// The field corresponding to the `dev` field.
    /// The dev field is the device number expressed as an integer.
    /// This field is not meaningful on Windows.
    DeviceNumberField,
    u64,
    "dev";

    /// The field corresponding to the `nlink` field.
    /// The nlink field is the number of hard links to the file
    /// expressed as an integer.
    NumberOfLinksField,
    u64,
    "nlink";

    /// The field corresponding to the `type` field.
    /// The type field encodes the type of the file.
    FileTypeField,
    FileType,
    "type";

    /// The field corresponding to the `symlink_target` field.
    /// For files of type symlink this evaluates to the result
    /// of readlink(2) on the file.
    SymlinkTargetField,
    Option<String>,
    "symlink_target";

    /// The field corresponding to the `new` field.
    /// The new field evaluates to true if a file is newer than
    /// the since generator criteria.
    ///
    /// Use of this field is discouraged as there are a number of
    /// situations in which the newness has a counter-intuitive
    /// value.  In addition, computing newness in a virtualized
    /// filesystem is relatively expensive.
    ///
    /// If your application needs to reason about the transition
    /// from `!exists -> exists` then you should track the
    /// `ExistsField` in your application.
    #[deprecated(note = "NewField can have counter-intuitive \
                         values in a number of situations so it \
                         is recommended that you track \
                         ExistsField instead")]
    NewField,
    bool,
    "new";
}

/// A macro to help define a type to hold file information from
/// a query.
/// This macro enables a type-safe way to define the set of fields
/// to be returned and de-serialize only those fields.
///
/// This defines a struct that will receive the name and content
/// hash fields from the results.  When used together with
/// `Client::query`, the query will automatically use the appropriate
/// list of field names:
///
/// ```
/// use watchman_client::prelude::*;
///
/// query_result_type! {
///     struct NameAndHash {
///         name: NameField,
///         hash: ContentSha1HexField,
///     }
/// }
/// ```
///
/// Each field type must be one of the field types provided by this crate,
/// which supply the Watchman field name and the deserialization of the value.
/// Watchman returns a bare value rather than an object when a query asks for
/// a single field, so a one-field result needs [`NameOnly`] instead.
///
/// The expansion names `::serde`, so the calling crate must depend on `serde`.
#[macro_export]
macro_rules! query_result_type {(
    $struct_vis:vis struct $tyname:ident {
        $($field_vis:vis $field_name:ident : $field_ty:ty),+ $(,)?
    }
    ) => (

#[derive(::serde::Deserialize, Debug, Clone)]
$struct_vis struct $tyname {
    $(
        #[serde(flatten)]
        $field_vis $field_name: $field_ty,
    )*
}

impl $crate::fields::QueryFieldList for $tyname {
    fn field_list() -> Vec <&'static str> {
         vec![
        $(
            <$field_ty as $crate::fields::QueryFieldName>::field_name(),
        )*
        ]
    }
}
    )
}

/// Use the `NameOnly` struct when your desired field list in your
/// query results consist only of the name field.
#[derive(Deserialize, Debug, Clone)]
#[serde(from = "PathBuf")]
pub struct NameOnly {
    pub name: NameField,
}

impl QueryFieldList for NameOnly {
    fn field_list() -> Vec<&'static str> {
        vec![NameField::field_name()]
    }
}

impl From<PathBuf> for NameOnly {
    fn from(path: PathBuf) -> Self {
        Self {
            name: NameField { val: path },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every typed field must name a field the daemon advertises.
    #[test]
    fn field_names_are_advertised_by_the_compatibility_profile() {
        let profile = include_str!("../../../docs/compatibility-profile.json");
        for name in FIELD_NAMES {
            assert!(
                profile.contains(&format!("\"field-{name}\"")),
                "profile does not advertise field {name}"
            );
        }
    }
}
