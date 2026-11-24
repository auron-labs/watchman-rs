/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Evaluation of query expressions against the files of a snapshot.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use pcre2::bytes::Regex;

use super::expensive::ExpensiveFieldCaches;
use super::glob::GlobMatcher;
use crate::file_metadata::{PlatformFileTypeExt, PlatformMetadataExt};
use crate::view::{FileRecord, QuerySnapshot};
use crate::wire_value::path_to_bytes;
use watchman_client::pdu::FileType;

#[derive(Clone, Copy, Debug)]
pub(super) enum RelOp {
    Eq(u64),
    Ne(u64),
    Gt(u64),
    Ge(u64),
    Lt(u64),
    Le(u64),
}

impl RelOp {
    fn compare(self, value: u64) -> bool {
        match self {
            Self::Eq(expected) => value == expected,
            Self::Ne(expected) => value != expected,
            Self::Gt(expected) => value > expected,
            Self::Ge(expected) => value >= expected,
            Self::Lt(expected) => value < expected,
            Self::Le(expected) => value <= expected,
        }
    }
}

/// Which timestamp a `since` term compares to its time value.
#[derive(Clone, Copy, Debug)]
pub(super) enum TimestampField {
    Observed,
    Created,
    Modified,
    Changed,
}

#[derive(Clone, Debug)]
pub(super) enum QueryExpression {
    True,
    False,
    Exists,
    Name {
        paths: Vec<String>,
        wholename: bool,
        case_insensitive: bool,
    },
    Match {
        matcher: GlobMatcher,
        wholename: bool,
    },
    Pcre {
        regex: Regex,
        wholename: bool,
    },
    DirName {
        path: PathBuf,
        depth: RelOp,
        case_insensitive: bool,
    },
    Type(FileType),
    Size(RelOp),
    Empty,
    Suffix(Vec<String>),
    /// `tick` is `None` for a clock string that does not parse, which
    /// selects every existing file.
    SinceClock {
        tick: Option<u64>,
        created: bool,
    },
    SinceTimestamp {
        timestamp: i64,
        field: TimestampField,
    },
    AllOf(Vec<QueryExpression>),
    AnyOf(Vec<QueryExpression>),
    Not(Box<QueryExpression>),
}

/// Per-query state shared by the terms and fields that need the filesystem.
pub(super) struct QueryRuntime<'a> {
    pub(super) snapshot: &'a QuerySnapshot,
    pub(super) caches: &'a ExpensiveFieldCaches,
    metadata_cache: HashMap<PathBuf, Option<std::fs::Metadata>>,
}

impl<'a> QueryRuntime<'a> {
    pub(super) fn new(snapshot: &'a QuerySnapshot, caches: &'a ExpensiveFieldCaches) -> Self {
        Self {
            snapshot,
            caches,
            metadata_cache: HashMap::new(),
        }
    }

    /// The current lstat of an existing file, or the last one the view saw of
    /// a deleted file.
    pub(super) fn metadata_for(&mut self, file: &FileRecord) -> Option<&std::fs::Metadata> {
        self.metadata_cache
            .entry(file.path.clone())
            .or_insert_with(|| {
                if file.exists {
                    std::fs::symlink_metadata(self.snapshot.root_path.join(&file.path)).ok()
                } else {
                    file.metadata.clone()
                }
            })
            .as_ref()
    }
}

/// The path a file is reported under: relative to `relative_root` when it is
/// inside it.
pub(super) fn relative_name<'a>(file: &'a FileRecord, relative_root: Option<&Path>) -> &'a Path {
    relative_root
        .and_then(|root| file.path.strip_prefix(root).ok())
        .unwrap_or(&file.path)
}

pub(super) fn in_relative_root(file: &FileRecord, relative_root: Option<&Path>) -> bool {
    relative_root.is_none_or(|root| file.path.starts_with(root))
}

/// The path a name, match or pcre term tests: the relative path for
/// `wholename`, otherwise just the final component.
fn match_candidate<'a>(
    file: &'a FileRecord,
    relative_root: Option<&Path>,
    wholename: bool,
) -> &'a Path {
    if wholename {
        return relative_name(file, relative_root);
    }
    file.path.file_name().map_or(&file.path, Path::new)
}

pub(super) fn suffix_matches(path: &Path, suffix: &str) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case(suffix))
}

fn name_matches(candidate: &Path, pattern: &str, case_insensitive: bool) -> bool {
    let candidate = path_to_bytes(candidate);
    if case_insensitive {
        candidate.eq_ignore_ascii_case(pattern.as_bytes())
    } else {
        candidate.as_ref() == pattern.as_bytes()
    }
}

/// The depth of `candidate`'s directory below `wanted`, or `None` when it
/// is not inside it.
fn dirname_depth(candidate: &Path, wanted: &Path, case_insensitive: bool) -> Option<u64> {
    let candidate_parts: Vec<_> = candidate
        .parent()?
        .components()
        .map(Component::as_os_str)
        .collect();
    let wanted_parts: Vec<_> = wanted.components().map(Component::as_os_str).collect();
    if wanted_parts.len() > candidate_parts.len() {
        return None;
    }
    let starts_with = wanted_parts
        .iter()
        .zip(&candidate_parts)
        .all(|(wanted, part)| {
            if case_insensitive {
                part.eq_ignore_ascii_case(wanted)
            } else {
                part == wanted
            }
        });
    starts_with.then(|| (candidate_parts.len() - wanted_parts.len()) as u64)
}

/// The Watchman file type of an lstat result.
pub(super) fn file_type_of(file_type: std::fs::FileType) -> FileType {
    if file_type.is_file() {
        FileType::Regular
    } else if file_type.is_dir() {
        FileType::Directory
    } else if file_type.is_symlink() {
        FileType::Symlink
    } else if file_type.is_block_device() {
        FileType::BlockSpecial
    } else if file_type.is_char_device() {
        FileType::CharSpecial
    } else if file_type.is_fifo() {
        FileType::Fifo
    } else if file_type.is_socket() {
        FileType::Socket
    } else {
        FileType::Unknown
    }
}

pub(super) fn evaluate(
    expression: &QueryExpression,
    file: &FileRecord,
    relative_root: Option<&Path>,
    runtime: &mut QueryRuntime<'_>,
) -> bool {
    match expression {
        QueryExpression::True => true,
        QueryExpression::False => false,
        QueryExpression::Exists => file.exists,
        QueryExpression::Name {
            paths,
            wholename,
            case_insensitive,
        } => {
            let candidate = match_candidate(file, relative_root, *wholename);
            paths
                .iter()
                .any(|path| name_matches(candidate, path, *case_insensitive))
        }
        QueryExpression::Match { matcher, wholename } => {
            matcher.matches_term(match_candidate(file, relative_root, *wholename), *wholename)
        }
        QueryExpression::Pcre { regex, wholename } => {
            let candidate = match_candidate(file, relative_root, *wholename);
            regex
                .is_match(path_to_bytes(candidate).as_ref())
                .unwrap_or_else(|err| {
                    crate::logging::write_log(
                        crate::logging::LogLevel::Err,
                        &format!("pcre match on {} failed: {err}", candidate.display()),
                    );
                    false
                })
        }
        QueryExpression::DirName {
            path,
            depth,
            case_insensitive,
        } => dirname_depth(relative_name(file, relative_root), path, *case_insensitive)
            .is_some_and(|depth_value| depth.compare(depth_value)),
        QueryExpression::Type(expected) => runtime
            .metadata_for(file)
            .is_some_and(|metadata| file_type_of(metadata.file_type()) == *expected),
        QueryExpression::Size(relop) => runtime
            .metadata_for(file)
            .filter(|metadata| metadata.file_type().is_file())
            .map(std::fs::Metadata::len)
            .is_some_and(|size| relop.compare(size)),
        QueryExpression::Empty => {
            let root_path = &runtime.snapshot.root_path;
            let full_path = root_path.join(&file.path);
            runtime.metadata_for(file).is_some_and(|metadata| {
                let file_type = metadata.file_type();
                if file_type.is_file() {
                    metadata.len() == 0
                } else if file_type.is_dir() {
                    std::fs::read_dir(&full_path).is_ok_and(|mut entries| entries.next().is_none())
                } else {
                    false
                }
            })
        }
        QueryExpression::Suffix(suffixes) => {
            let name = relative_name(file, relative_root);
            suffixes.iter().any(|suffix| suffix_matches(name, suffix))
        }
        QueryExpression::SinceClock { tick, created } => match tick {
            Some(tick) if !runtime.snapshot.is_fresh_instance => {
                let file_tick = if *created {
                    file.created_tick
                } else {
                    file.observed_tick
                };
                file_tick > *tick
            }
            _ => file.exists,
        },
        QueryExpression::SinceTimestamp { timestamp, field } => match field {
            TimestampField::Observed => file.exists && file.observed_timestamp >= *timestamp,
            TimestampField::Created => file.exists && file.created_timestamp >= *timestamp,
            TimestampField::Modified => runtime
                .metadata_for(file)
                .map(PlatformMetadataExt::mtime)
                .is_some_and(|mtime| mtime >= *timestamp),
            TimestampField::Changed => runtime
                .metadata_for(file)
                .map(PlatformMetadataExt::ctime)
                .is_some_and(|ctime| ctime >= *timestamp),
        },
        QueryExpression::AllOf(terms) => terms
            .iter()
            .all(|term| evaluate(term, file, relative_root, runtime)),
        QueryExpression::AnyOf(terms) => terms
            .iter()
            .any(|term| evaluate(term, file, relative_root, runtime)),
        QueryExpression::Not(term) => !evaluate(term, file, relative_root, runtime),
    }
}
