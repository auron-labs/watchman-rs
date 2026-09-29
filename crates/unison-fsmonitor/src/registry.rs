use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use crate::backend::{Backend, BackendWatch, WatchRequest};
use crate::protocol::ProtocolError;

#[derive(Debug)]
struct PhysicalWatch {
    handle: BackendWatch,
    owners: HashSet<u64>,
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
        if let Some(watch) = self.physical.get_mut(&path) {
            watch.owners.insert(logical_id);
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
                    owners: HashSet::from([logical_id]),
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

    #[cfg(test)]
    pub(crate) fn physical_count(&self) -> usize {
        self.physical.len()
    }
}
