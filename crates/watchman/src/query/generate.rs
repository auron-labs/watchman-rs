/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Query generators: which files a query considers before its expression
//! filters them.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use super::eval::{relative_name, suffix_matches};
use super::parse::{ParsedQuery, QuerySince};
use crate::view::{FileRecord, QuerySnapshot};

#[derive(Clone, Debug)]
pub(super) struct ParsedPath {
    pub(super) path: PathBuf,
    /// A negative depth is unlimited.
    pub(super) depth: i64,
}

/// What a `since` generator selects: files observed after a tick or at a
/// time.
enum SinceGenerator {
    AfterTick(u64),
    FromTimestamp(i64),
}

fn since_generator(snapshot: &QuerySnapshot, since: Option<&QuerySince>) -> Option<SinceGenerator> {
    match since? {
        QuerySince::Timestamp(timestamp) => Some(SinceGenerator::FromTimestamp(*timestamp)),
        QuerySince::Clock(_) if snapshot.is_fresh_instance => None,
        QuerySince::Clock(_) => snapshot.since_tick.map(SinceGenerator::AfterTick),
    }
}

/// The indexes into `snapshot.files` the query's generators select, in
/// generator order; every file when the query has no generator.
pub(super) fn candidate_indexes(
    snapshot: &QuerySnapshot,
    query: &ParsedQuery,
    relative_root: Option<&Path>,
) -> Vec<usize> {
    let mut generated = false;
    let mut candidates = Vec::new();

    if let Some(since) = since_generator(snapshot, query.since.as_ref()) {
        generated = true;
        candidates.extend(
            snapshot
                .files
                .iter()
                .enumerate()
                .filter(|(_, file)| match since {
                    SinceGenerator::AfterTick(tick) => file.observed_tick > tick,
                    SinceGenerator::FromTimestamp(timestamp) => {
                        file.observed_timestamp >= timestamp
                    }
                })
                .map(|(index, _)| index),
        );
    }

    if let Some(paths) = query.path.as_ref() {
        generated = true;
        for path in paths {
            for (index, file) in snapshot.files.iter().enumerate() {
                if path_matches(
                    snapshot.root_path.as_path(),
                    file,
                    relative_name(file, relative_root),
                    path,
                ) {
                    candidates.push(index);
                }
            }
        }
    }

    if let Some(globs) = query.glob.as_ref() {
        generated = true;
        for (index, file) in snapshot.files.iter().enumerate() {
            let name = relative_name(file, relative_root);
            if globs.iter().any(|glob| glob.matches_generated(name)) {
                candidates.push(index);
            }
        }
    }

    if let Some(suffixes) = query.suffix.as_ref() {
        generated = true;
        for (index, file) in snapshot.files.iter().enumerate() {
            let name = relative_name(file, relative_root);
            if suffixes.iter().any(|suffix| suffix_matches(name, suffix)) {
                candidates.push(index);
            }
        }
    }

    if !generated {
        return (0..snapshot.files.len()).collect();
    }

    if query.dedup_results {
        let mut seen = HashSet::new();
        candidates
            .retain(|index| seen.insert(relative_name(&snapshot.files[*index], relative_root)));
    }
    candidates
}

fn path_matches(root_path: &Path, file: &FileRecord, candidate: &Path, path: &ParsedPath) -> bool {
    if candidate == path.path {
        // A path generator naming a directory selects what is below it, not
        // the directory.
        return file.exists
            && std::fs::symlink_metadata(root_path.join(&file.path))
                .map_or(true, |metadata| !metadata.file_type().is_dir());
    }
    let Ok(below) = candidate.strip_prefix(&path.path) else {
        return false;
    };
    usize::try_from(path.depth).map_or(true, |max_depth| below.components().count() <= max_depth)
}
