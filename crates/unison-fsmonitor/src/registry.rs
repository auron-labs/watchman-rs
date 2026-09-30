use std::collections::HashMap;
use std::path::PathBuf;

use crate::backend::{Backend, BackendWatch, WatchRequest};
use crate::protocol::ProtocolError;

/// One logical owner of a shared physical watch.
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
        let remove_physical = {
            let physical = self
                .physical
                .get_mut(&path)
                .expect("logical watch always has a physical watch");
            physical.owners.remove(&logical_id);
            physical.owners.is_empty()
        };
        if remove_physical {
            let physical = self
                .physical
                .remove(&path)
                .expect("physical watch exists until its final owner is removed");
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

    /// Whether events carrying this handle are still meaningful: a handle is
    /// live while at least one logical owner keeps its physical watch open.
    pub fn is_live(&self, handle: BackendWatch) -> bool {
        self.physical.values().any(|watch| watch.handle == handle)
    }

    /// The event generation `logical_id` joined its physical watch after,
    /// when the logical watch is mapped. Staleness is judged by this owner's
    /// own membership: an event produced before the owner joined must not
    /// reach it through any route, including a fallback route belonging to a
    /// different physical watch.
    pub fn owner_join_own(&self, logical_id: u64) -> Option<u64> {
        let path = self.logical_to_physical.get(&logical_id)?;
        self.physical
            .get(path)?
            .owners
            .get(&logical_id)
            .map(|owner| owner.joined_after)
    }

    /// The event generation `logical_id` joined `handle` after, when that
    /// logical watch owns a share of the physical watch. `None` means the
    /// logical watch maps to a different physical watch (or is unmapped), so
    /// deliveries tagged with this handle do not apply to it.
    pub fn owner_join(&self, logical_id: u64, handle: BackendWatch) -> Option<u64> {
        let path = self.logical_to_physical.get(&logical_id)?;
        let watch = self.physical.get(path)?;
        if watch.handle != handle {
            return None;
        }
        watch
            .owners
            .get(&logical_id)
            .map(|owner| owner.joined_after)
    }

    #[cfg(test)]
    pub(crate) fn physical_count(&self) -> usize {
        self.physical.len()
    }
}
