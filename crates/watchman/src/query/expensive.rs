/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The fields that read file contents (`content.sha1hex`, `symlink_target`)
//! and the per-root caches that spare re-reading unchanged files.

use std::fmt::Write as _;
use std::io::Read;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use lru::LruCache;
use serde_json::{Value, json};
use sha1::{Digest, Sha1};

use crate::file_metadata::PlatformMetadataExt;
use crate::sync::lock;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExpensiveField {
    Sha1Hex,
    SymlinkTarget,
}

/// A file as it was when its value was computed: a change to any of these
/// invalidates the cached value.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct CacheKey {
    path: PathBuf,
    file_size: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
    ctime_sec: i64,
    ctime_nsec: i64,
}

impl CacheKey {
    fn new(path: &Path, metadata: &std::fs::Metadata) -> Self {
        Self {
            path: path.to_path_buf(),
            file_size: metadata.len(),
            mtime_sec: metadata.mtime(),
            mtime_nsec: metadata.mtime_nsec(),
            ctime_sec: metadata.ctime(),
            ctime_nsec: metadata.ctime_nsec(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ExpensiveFieldCacheStats {
    pub items: usize,
    pub max_items: usize,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
}

/// An LRU cache that counts hits, misses and evictions. A capacity of zero
/// disables caching: nothing is stored and every lookup is a miss.
#[derive(Debug)]
struct BoundedCache {
    max_items: usize,
    entries: Option<LruCache<CacheKey, Value>>,
    hits: u64,
    misses: u64,
    evictions: u64,
}

impl BoundedCache {
    fn new(max_items: usize) -> Self {
        Self {
            max_items,
            entries: NonZeroUsize::new(max_items).map(LruCache::new),
            hits: 0,
            misses: 0,
            evictions: 0,
        }
    }

    fn get(&mut self, key: &CacheKey) -> Option<Value> {
        let value = self
            .entries
            .as_mut()
            .and_then(|entries| entries.get(key).cloned());
        if value.is_some() {
            self.hits += 1;
        } else {
            self.misses += 1;
        }
        value
    }

    fn insert(&mut self, key: CacheKey, value: Value) {
        let Some(entries) = self.entries.as_mut() else {
            return;
        };
        // `push` also returns the previous entry when `key` was already cached;
        // only a new key can evict another for capacity.
        let replaced = entries.contains(&key);
        if entries.push(key, value).is_some() && !replaced {
            self.evictions += 1;
        }
    }

    fn stats(&self) -> ExpensiveFieldCacheStats {
        ExpensiveFieldCacheStats {
            items: self.entries.as_ref().map_or(0, LruCache::len),
            max_items: self.max_items,
            hits: self.hits,
            misses: self.misses,
            evictions: self.evictions,
        }
    }
}

/// One root's caches of expensive field values.
#[derive(Debug)]
pub struct ExpensiveFieldCaches {
    sha1hex: Mutex<BoundedCache>,
    symlink_target: Mutex<BoundedCache>,
}

impl ExpensiveFieldCaches {
    pub fn new(sha1hex_max_items: usize, symlink_target_max_items: usize) -> Self {
        Self {
            sha1hex: Mutex::new(BoundedCache::new(sha1hex_max_items)),
            symlink_target: Mutex::new(BoundedCache::new(symlink_target_max_items)),
        }
    }

    fn cache(&self, field: ExpensiveField) -> std::sync::MutexGuard<'_, BoundedCache> {
        lock(match field {
            ExpensiveField::Sha1Hex => &self.sha1hex,
            ExpensiveField::SymlinkTarget => &self.symlink_target,
        })
    }

    pub fn stats(&self, field: ExpensiveField) -> ExpensiveFieldCacheStats {
        self.cache(field).stats()
    }

    /// The value of `field` for the file at `full_path` (`relative_path` below
    /// the root), whose lstat result is `metadata`. A lookup without
    /// metadata cannot be keyed, so it is a miss and is not cached.
    pub(super) fn value(
        &self,
        field: ExpensiveField,
        relative_path: &Path,
        full_path: &Path,
        metadata: Option<&std::fs::Metadata>,
    ) -> Value {
        let Some(metadata) = metadata else {
            self.cache(field).misses += 1;
            return compute(
                field,
                full_path,
                std::fs::symlink_metadata(full_path).as_ref(),
            );
        };
        let key = CacheKey::new(relative_path, metadata);
        if let Some(value) = self.cache(field).get(&key) {
            return value;
        }
        let value = compute(field, full_path, Ok(metadata));
        self.cache(field).insert(key, value.clone());
        value
    }
}

fn compute(
    field: ExpensiveField,
    path: &Path,
    metadata: Result<&std::fs::Metadata, &std::io::Error>,
) -> Value {
    match (field, metadata) {
        (ExpensiveField::SymlinkTarget, Ok(metadata)) if metadata.file_type().is_symlink() => {
            std::fs::read_link(path)
                .map_or(Value::Null, |target| crate::wire_value::path_value(&target))
        }
        (ExpensiveField::SymlinkTarget, _) => Value::Null,
        (ExpensiveField::Sha1Hex, Ok(metadata)) if metadata.file_type().is_symlink() => Value::Null,
        (ExpensiveField::Sha1Hex, Ok(_)) => {
            sha1hex_of_file(path).map_or_else(|err| sha1hex_failure(path, &err), |hex| json!(hex))
        }
        (ExpensiveField::Sha1Hex, Err(err)) => sha1hex_failure(path, err),
    }
}

/// A vanished file or a directory has no hash; any other failure is reported
/// in place of the value.
fn sha1hex_failure(path: &Path, err: &std::io::Error) -> Value {
    if matches!(
        err.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::IsADirectory
    ) {
        return Value::Null;
    }
    let message = match err.kind() {
        std::io::ErrorKind::PermissionDenied => "Permission denied".to_string(),
        _ => err.to_string(),
    };
    json!({"error": format!("w_stm_open {}: {}", path.display(), message)})
}

fn sha1hex_of_file(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha1::new();
    let mut buffer = vec![0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            // digest 0.11 digests implement neither `LowerHex` nor `io::Write`.
            return Ok(hasher.finalize().iter().fold(
                String::with_capacity(40),
                |mut hex, byte| {
                    let _ = write!(hex, "{byte:02x}");
                    hex
                },
            ));
        }
        hasher.update(&buffer[..read]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(name: &str) -> CacheKey {
        CacheKey {
            path: PathBuf::from(name),
            file_size: 0,
            mtime_sec: 0,
            mtime_nsec: 0,
            ctime_sec: 0,
            ctime_nsec: 0,
        }
    }

    #[test]
    fn bounded_cache_counts_hits_misses_and_evictions() {
        let mut cache = BoundedCache::new(2);
        cache.insert(key("a"), Value::from("a"));
        cache.insert(key("b"), Value::from("b"));

        assert_eq!(cache.get(&key("a")), Some(Value::from("a")));
        cache.insert(key("c"), Value::from("c"));

        assert_eq!(cache.get(&key("b")), None, "b was least recent");
        assert_eq!(
            cache.stats(),
            ExpensiveFieldCacheStats {
                items: 2,
                max_items: 2,
                hits: 1,
                misses: 1,
                evictions: 1,
            }
        );
    }

    #[test]
    fn replacing_an_entry_is_not_an_eviction() {
        let mut cache = BoundedCache::new(1);
        cache.insert(key("a"), Value::from("old"));
        cache.insert(key("a"), Value::from("new"));

        assert_eq!(cache.get(&key("a")), Some(Value::from("new")));
        assert_eq!(cache.stats().evictions, 0);
    }

    #[test]
    fn each_field_has_its_own_cache() {
        let caches = ExpensiveFieldCaches::new(2, 3);
        assert_eq!(caches.stats(ExpensiveField::Sha1Hex).max_items, 2);
        assert_eq!(caches.stats(ExpensiveField::SymlinkTarget).max_items, 3);
    }
}
