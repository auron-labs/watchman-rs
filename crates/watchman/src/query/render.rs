/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The files of a query result and the fields reported for each.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use super::eval::{QueryRuntime, evaluate, file_type_of, in_relative_root, relative_name};
use super::expensive::ExpensiveField;
use super::generate::candidate_indexes;
use super::parse::{ParsedQuery, QueryField, QuerySince};
use crate::file_metadata::PlatformMetadataExt;
use crate::view::{FileRecord, QuerySnapshot, render_clock};

#[derive(Clone, Copy, Debug)]
pub(super) enum TimeKind {
    Modified,
    Changed,
    Accessed,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum TimeUnit {
    Seconds,
    Milli,
    Micro,
    Nano,
    Float,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Field {
    Name,
    Exists,
    New,
    Size,
    Mode,
    Uid,
    Gid,
    Ino,
    Dev,
    Nlink,
    Type,
    Cclock,
    Oclock,
    SymlinkTarget,
    ContentSha1Hex,
    Time(TimeKind, TimeUnit),
}

/// Every field a query can request, by wire name, in the order the
/// `field-*` capabilities list them.
const FIELDS: [(&str, Field); 30] = [
    ("cclock", Field::Cclock),
    ("content.sha1hex", Field::ContentSha1Hex),
    ("atime", Field::Time(TimeKind::Accessed, TimeUnit::Seconds)),
    ("atime_f", Field::Time(TimeKind::Accessed, TimeUnit::Float)),
    ("atime_ms", Field::Time(TimeKind::Accessed, TimeUnit::Milli)),
    ("atime_ns", Field::Time(TimeKind::Accessed, TimeUnit::Nano)),
    ("atime_us", Field::Time(TimeKind::Accessed, TimeUnit::Micro)),
    ("ctime", Field::Time(TimeKind::Changed, TimeUnit::Seconds)),
    ("ctime_f", Field::Time(TimeKind::Changed, TimeUnit::Float)),
    ("ctime_ms", Field::Time(TimeKind::Changed, TimeUnit::Milli)),
    ("ctime_ns", Field::Time(TimeKind::Changed, TimeUnit::Nano)),
    ("ctime_us", Field::Time(TimeKind::Changed, TimeUnit::Micro)),
    ("dev", Field::Dev),
    ("exists", Field::Exists),
    ("gid", Field::Gid),
    ("ino", Field::Ino),
    ("mode", Field::Mode),
    ("mtime", Field::Time(TimeKind::Modified, TimeUnit::Seconds)),
    ("mtime_f", Field::Time(TimeKind::Modified, TimeUnit::Float)),
    ("mtime_ms", Field::Time(TimeKind::Modified, TimeUnit::Milli)),
    ("mtime_ns", Field::Time(TimeKind::Modified, TimeUnit::Nano)),
    ("mtime_us", Field::Time(TimeKind::Modified, TimeUnit::Micro)),
    ("name", Field::Name),
    ("new", Field::New),
    ("nlink", Field::Nlink),
    ("oclock", Field::Oclock),
    ("size", Field::Size),
    ("symlink_target", Field::SymlinkTarget),
    ("type", Field::Type),
    ("uid", Field::Uid),
];

pub(super) fn parse_field(name: &str) -> Option<Field> {
    FIELDS
        .iter()
        .find_map(|(field_name, field)| (*field_name == name).then_some(*field))
}

pub(crate) fn field_capabilities() -> impl Iterator<Item = String> {
    FIELDS.iter().map(|(name, _)| format!("field-{name}"))
}

pub(super) fn render_files(
    snapshot: &QuerySnapshot,
    query: &ParsedQuery,
    scm_changed_files: Option<&BTreeSet<PathBuf>>,
    runtime: &mut QueryRuntime<'_>,
) -> Vec<Value> {
    let relative_root = query.relative_root.as_deref();
    let mut rendered = Vec::new();
    let candidates = if scm_changed_files.is_some() {
        (0..snapshot.files.len()).collect()
    } else {
        candidate_indexes(snapshot, query, relative_root)
    };
    let mut rendered_scm_files = BTreeSet::new();

    for index in candidates {
        let file = &snapshot.files[index];
        if scm_changed_files.is_none() && snapshot.is_fresh_instance && !file.exists {
            continue;
        }
        if !selects(file, query, relative_root, runtime) {
            continue;
        }
        if let Some(scm_changed_files) = scm_changed_files {
            if !scm_changed_files.contains(&file.path) {
                continue;
            }
            rendered_scm_files.insert(file.path.clone());
        }
        rendered.push(render_file(file, query, snapshot, runtime));
    }

    // Source control reports changed files the view no longer has; they are
    // answered as deleted.
    for path in scm_changed_files.into_iter().flatten() {
        if rendered_scm_files.contains(path) {
            continue;
        }
        let file = FileRecord {
            observed_tick: snapshot.current_tick,
            ..FileRecord::first_seen(path.clone(), false, 0, 0)
        };
        if selects(&file, query, relative_root, runtime) {
            rendered.push(render_file(&file, query, snapshot, runtime));
        }
    }

    rendered
}

/// Whether the file is inside the relative root and passes the expression.
fn selects(
    file: &FileRecord,
    query: &ParsedQuery,
    relative_root: Option<&Path>,
    runtime: &mut QueryRuntime<'_>,
) -> bool {
    !relative_name(file, relative_root).as_os_str().is_empty()
        && in_relative_root(file, relative_root)
        && query
            .expression
            .as_ref()
            .is_none_or(|expression| evaluate(expression, file, relative_root, runtime))
}

/// A bare value when exactly one field is requested (as the pinned oracle
/// does), an object otherwise.
fn render_file(
    file: &FileRecord,
    query: &ParsedQuery,
    snapshot: &QuerySnapshot,
    runtime: &mut QueryRuntime<'_>,
) -> Value {
    let name = relative_name(file, query.relative_root.as_deref());
    if let [QueryField { field, .. }] = query.fields.as_slice() {
        return render_field(file, *field, name, query.since.as_ref(), snapshot, runtime);
    }
    Value::Object(
        query
            .fields
            .iter()
            .map(|QueryField { name: key, field }| {
                (
                    key.clone(),
                    render_field(file, *field, name, query.since.as_ref(), snapshot, runtime),
                )
            })
            .collect::<Map<_, _>>(),
    )
}

fn render_field(
    file: &FileRecord,
    field: Field,
    name: &Path,
    query_since: Option<&QuerySince>,
    snapshot: &QuerySnapshot,
    runtime: &mut QueryRuntime<'_>,
) -> Value {
    let metadata_value = |runtime: &mut QueryRuntime<'_>, read: fn(&std::fs::Metadata) -> Value| {
        runtime.metadata_for(file).map_or(Value::Null, read)
    };
    match field {
        Field::Name => crate::wire_value::path_value(name),
        Field::Exists => json!(file.exists),
        Field::New => json!(is_new(file, snapshot, query_since, runtime)),
        Field::Size => metadata_value(runtime, |metadata| json!(metadata.len())),
        Field::Mode => metadata_value(runtime, |metadata| json!(metadata.mode())),
        Field::Uid => metadata_value(runtime, |metadata| json!(metadata.uid())),
        Field::Gid => metadata_value(runtime, |metadata| json!(metadata.gid())),
        Field::Ino => metadata_value(runtime, |metadata| json!(metadata.ino())),
        Field::Dev => metadata_value(runtime, |metadata| json!(metadata.dev())),
        Field::Nlink => metadata_value(runtime, |metadata| json!(metadata.nlink())),
        Field::Type => metadata_value(runtime, |metadata| {
            json!(file_type_of(metadata.file_type()).to_string())
        }),
        Field::Cclock => json!(render_clock(&snapshot.clock_prefix, file.created_tick)),
        Field::Oclock => json!(render_clock(&snapshot.clock_prefix, file.observed_tick)),
        Field::SymlinkTarget => expensive_value(file, ExpensiveField::SymlinkTarget, runtime),
        Field::ContentSha1Hex => expensive_value(file, ExpensiveField::Sha1Hex, runtime),
        Field::Time(kind, unit) => render_time(runtime.metadata_for(file), kind, unit),
    }
}

fn expensive_value(
    file: &FileRecord,
    field: ExpensiveField,
    runtime: &mut QueryRuntime<'_>,
) -> Value {
    if !file.exists {
        return Value::Null;
    }
    let caches = runtime.caches;
    let full_path = runtime.snapshot.root_path.join(&file.path);
    caches.value(field, &file.path, &full_path, runtime.metadata_for(file))
}

fn is_new(
    file: &FileRecord,
    snapshot: &QuerySnapshot,
    since: Option<&QuerySince>,
    runtime: &mut QueryRuntime<'_>,
) -> bool {
    if snapshot.is_fresh_instance {
        return true;
    }
    match since {
        None => true,
        Some(QuerySince::Clock(_)) => snapshot
            .since_tick
            .is_none_or(|tick| file.created_tick > tick),
        Some(QuerySince::Timestamp(timestamp)) => runtime
            .metadata_for(file)
            .is_some_and(|metadata| *timestamp > metadata.ctime()),
    }
}

fn render_time(metadata: Option<&std::fs::Metadata>, kind: TimeKind, unit: TimeUnit) -> Value {
    let Some(metadata) = metadata else {
        return Value::Null;
    };
    let (secs, nanos) = match kind {
        TimeKind::Modified => (metadata.mtime(), metadata.mtime_nsec()),
        TimeKind::Changed => (metadata.ctime(), metadata.ctime_nsec()),
        TimeKind::Accessed => (metadata.atime(), metadata.atime_nsec()),
    };
    let scaled = |per_second: i64| {
        json!(secs.saturating_mul(per_second) + nanos.saturating_mul(per_second) / 1_000_000_000)
    };
    match unit {
        TimeUnit::Seconds => json!(secs),
        TimeUnit::Milli => scaled(1_000),
        TimeUnit::Micro => scaled(1_000_000),
        TimeUnit::Nano => scaled(1_000_000_000),
        #[expect(
            clippy::cast_precision_loss,
            reason = "float timestamps are approximate by definition"
        )]
        TimeUnit::Float => json!(secs as f64 + (nanos as f64 * 1e-9)),
    }
}
