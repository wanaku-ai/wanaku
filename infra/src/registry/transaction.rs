//! Management requests can perform several related registry writes. Stage
//! those writes on a private registry, then commit and publish them together.

use std::sync::{Arc, MutexGuard, PoisonError, atomic::Ordering};

use dashmap::DashMap;
use wanaku_types::persistence::PersistenceError;

use super::{ForwardChanges, RuntimeRegistry};

/// A staged group of registry writes.
///
/// The transaction holds the registry writer lock, so no other write can
/// conflict with it. Keep it short: run discovery and other external work
/// before [`RuntimeRegistry::begin_transaction`]. Until the transaction ends,
/// write only to [`RegistryTransaction::registry`]. A write to the live
/// registry from the same thread deadlocks.
pub struct RegistryTransaction<'a> {
    live: &'a RuntimeRegistry,
    changes: MutexGuard<'a, ForwardChanges>,
    staged: RuntimeRegistry,
}

impl RuntimeRegistry {
    /// Lock out other writers and create a private view. The view includes
    /// transient inventory, admission identities, and discovery tokens, which
    /// are deliberately absent from the persisted snapshot.
    pub fn begin_transaction(&self) -> RegistryTransaction<'_> {
        let changes = self.lock_namespaces();
        let staged = Self {
            agents: Arc::new((*self.agents).clone()),
            tools: Arc::new((*self.tools).clone()),
            resources: Arc::new((*self.resources).clone()),
            prompts: Arc::new((*self.prompts).clone()),
            forwards: Arc::new((*self.forwards).clone()),
            namespaces: Arc::new((*self.namespaces).clone()),
            bindings: Arc::new((*self.bindings).clone()),
            staged: true,
            ..Self::new()
        };
        staged.inject_request_id.store(
            self.inject_request_id.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        // Staged writes drop the tokens of the entries they change. Probes of
        // unrelated forwards stay valid after the commit.
        *staged.lock_namespaces() = changes.clone();
        RegistryTransaction {
            live: self,
            changes,
            staged,
        }
    }
}

impl RegistryTransaction<'_> {
    #[must_use]
    pub const fn registry(&self) -> &RuntimeRegistry {
        &self.staged
    }

    /// Call on a blocking thread. The writer lock is held through the commit,
    /// so no later snapshot can supersede this request before its result
    /// arrives. Readers see the previous view until the short publication.
    pub fn commit(self) -> Result<(), PersistenceError> {
        let Self {
            live,
            mut changes,
            staged,
        } = self;
        // A handler can clone its registry. Freeze the staged maps through
        // publication so a retained clone cannot alter the committed result.
        let staged_lock = Arc::clone(&staged.namespace_lock);
        let mut frozen = staged_lock.lock().unwrap_or_else(PoisonError::into_inner);
        if !staged.changed.load(Ordering::Relaxed) {
            return Ok(());
        }
        if let Some(persistence) = &live.persistence {
            persistence.commit(staged.snapshot())?;
        }

        publish(live, staged);
        *changes = std::mem::take(&mut *frozen);
        Ok(())
    }
}

fn publish(live: &RuntimeRegistry, staged: RuntimeRegistry) {
    let _publication = live.lock_forward_publication();
    for entry in live.forwards.iter() {
        if staged
            .forwards
            .get(entry.key())
            .is_none_or(|next| !Arc::ptr_eq(&next.admission.0, &entry.admission.0))
        {
            entry.close_admission();
        }
    }
    replace(&live.agents, staged.agents);
    replace(&live.tools, staged.tools);
    replace(&live.resources, staged.resources);
    replace(&live.prompts, staged.prompts);
    replace(&live.forwards, staged.forwards);
    replace(&live.namespaces, staged.namespaces);
    replace(&live.bindings, staged.bindings);
}

fn replace<K: Clone + Eq + std::hash::Hash, V: Clone>(
    live: &DashMap<K, V>,
    staged: Arc<DashMap<K, V>>,
) {
    live.clear();
    for (key, value) in Arc::unwrap_or_clone(staged) {
        live.insert(key, value);
    }
}
