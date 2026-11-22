use std::collections::HashMap;
use std::path::PathBuf;

use crate::backend::{Backend, BackendWatch, WatchRequest};
use crate::protocol::ProtocolError;

#[derive(Debug)]
struct OwnerEntry {
    /// The backend's next event generation at the moment this owner
    /// (re)joined. Events tagged below it were produced before the owner's
    /// membership and must not be delivered to its replica.
    joined_after: u64,
}

#[derive(Debug)]
struct PhysicalWatch {
    handle: BackendWatch,
    owners: HashMap<u64, OwnerEntry>,
}

/// Owns physical watches independently from replicas. An identical physical
/// path is watched once and survives until its final logical owner is removed.
#[derive(Debug, Default)]
pub struct WatchRegistry {
    physical: HashMap<PathBuf, PhysicalWatch>,
    logical_to_physical: HashMap<u64, PathBuf>,
}

impl WatchRegistry {
    pub async fn add<B: Backend>(
        &mut self,
        backend: &mut B,
        logical_id: u64,
        generation: u64,
        path: PathBuf,
    ) -> Result<(), ProtocolError> {
        if let Some(existing) = self.logical_to_physical.get(&logical_id) {
            if existing == &path {
                return Ok(());
            }
            self.remove(backend, logical_id).await?;
        }
        let joined_after = backend.event_generation();
        if let Some(watch) = self.physical.get_mut(&path) {
            watch.owners.insert(logical_id, OwnerEntry { joined_after });
        } else {
            let handle = backend
                .watch(WatchRequest {
                    logical_id,
                    generation,
                    path: path.clone(),
                })
                .await?;
            self.physical.insert(
                path.clone(),
                PhysicalWatch {
                    handle,
                    owners: HashMap::from([(logical_id, OwnerEntry { joined_after })]),
                },
            );
        }
        self.logical_to_physical.insert(logical_id, path);
        Ok(())
    }

    pub async fn remove<B: Backend>(
        &mut self,
        backend: &mut B,
        logical_id: u64,
    ) -> Result<(), ProtocolError> {
        let Some(path) = self.logical_to_physical.remove(&logical_id) else {
            return Ok(());
        };
        let Some(physical) = self.physical.get_mut(&path) else {
            return Ok(());
        };
        physical.owners.remove(&logical_id);
        if !physical.owners.is_empty() {
            return Ok(());
        }
        if let Some(physical) = self.physical.remove(&path) {
            backend.unwatch(physical.handle).await?;
        }
        Ok(())
    }

    pub async fn remove_many<B: Backend>(
        &mut self,
        backend: &mut B,
        logical_ids: impl IntoIterator<Item = u64>,
    ) -> Result<(), ProtocolError> {
        for logical_id in logical_ids {
            self.remove(backend, logical_id).await?;
        }
        Ok(())
    }

    /// A handle is live while at least one logical owner keeps its physical
    /// watch open.
    pub fn is_live(&self, handle: BackendWatch) -> bool {
        self.physical.values().any(|watch| watch.handle == handle)
    }

    /// The event generation `logical_id` joined its physical watch after, or
    /// `None` when the logical watch is unmapped.
    pub fn joined_after(&self, logical_id: u64) -> Option<u64> {
        let path = self.logical_to_physical.get(&logical_id)?;
        self.physical
            .get(path)?
            .owners
            .get(&logical_id)
            .map(|owner| owner.joined_after)
    }
}
