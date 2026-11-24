use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::path::PathBuf;

use crate::backend::{Backend, BackendWatch};
use crate::protocol::ProtocolError;

#[derive(Debug)]
struct PhysicalWatch {
    handle: BackendWatch,
    /// Logical owner to the backend's next event generation at the moment it
    /// joined. Events tagged below it were produced before the owner's
    /// membership and must not be delivered to its replica.
    owners: HashMap<u64, u64>,
}

/// Owns physical watches independently from replicas. An identical physical
/// path is watched once and survives until its final logical owner is removed.
#[derive(Debug, Default)]
pub(crate) struct WatchRegistry {
    physical: HashMap<PathBuf, PhysicalWatch>,
    logical_to_physical: HashMap<u64, PathBuf>,
}

impl WatchRegistry {
    /// Register `logical_id`, a fresh id, as an owner of `path`.
    pub(crate) async fn add<B: Backend>(
        &mut self,
        backend: &mut B,
        logical_id: u64,
        path: PathBuf,
    ) -> Result<(), ProtocolError> {
        let joined_after = backend.event_generation();
        if let Some(watch) = self.physical.get_mut(&path) {
            watch.owners.insert(logical_id, joined_after);
        } else {
            let handle = backend.watch(path.clone()).await?;
            self.physical.insert(
                path.clone(),
                PhysicalWatch {
                    handle,
                    owners: HashMap::from([(logical_id, joined_after)]),
                },
            );
        }
        self.logical_to_physical.insert(logical_id, path);
        Ok(())
    }

    pub(crate) async fn remove_many<B: Backend>(
        &mut self,
        backend: &mut B,
        logical_ids: impl IntoIterator<Item = u64>,
    ) -> Result<(), ProtocolError> {
        for logical_id in logical_ids {
            let Some(path) = self.logical_to_physical.remove(&logical_id) else {
                continue;
            };
            if let Entry::Occupied(mut watch) = self.physical.entry(path) {
                watch.get_mut().owners.remove(&logical_id);
                if watch.get().owners.is_empty() {
                    backend.unwatch(watch.remove().handle).await?;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn joined_after(&self, logical_id: u64) -> Option<u64> {
        let path = self.logical_to_physical.get(&logical_id)?;
        self.physical.get(path)?.owners.get(&logical_id).copied()
    }
}
