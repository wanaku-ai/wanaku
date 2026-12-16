//! Management requests can perform several related registry writes. Stage
//! those writes on a private registry while discovery runs without live locks.

use std::sync::{Arc, atomic::Ordering};

use dashmap::DashMap;

use super::RuntimeRegistry;

pub struct RegistryTransaction {
    live: RuntimeRegistry,
    staged: RuntimeRegistry,
    generation: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum CommitError {
    #[error("registry changed during the request")]
    Conflict,
    #[error("registry persistence unavailable")]
    Unavailable,
}

impl RuntimeRegistry {
    /// Create a private view that includes transient inventory and admission
    /// identities, which are deliberately absent from the persisted snapshot.
    pub fn begin_transaction(&self) -> RegistryTransaction {
        let _guard = self.lock_namespaces();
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
        RegistryTransaction {
            live: self.clone(),
            staged,
            generation: self.generation.load(Ordering::Relaxed),
        }
    }
}

impl RegistryTransaction {
    #[must_use]
    pub const fn registry(&self) -> &RuntimeRegistry {
        &self.staged
    }

    /// Call on a blocking thread. Hold the writer lock through the commit so
    /// no later snapshot can supersede this request before its result arrives.
    /// Readers continue to see the previous view until the short publication.
    pub fn commit(self) -> Result<(), CommitError> {
        let Self {
            live,
            staged,
            generation,
        } = self;
        // A handler can clone its registry. Freeze the staged maps through
        // publication so a retained clone cannot alter the committed result.
        let staged_lock = Arc::clone(&staged.namespace_lock);
        let _frozen = staged_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if staged.generation.load(Ordering::Relaxed) == 0 {
            return Ok(());
        }
        let mut changes = live.lock_namespaces();
        if live.generation.load(Ordering::Relaxed) != generation {
            return Err(CommitError::Conflict);
        }
        if let Some(persistence) = &live.persistence {
            persistence
                .commit(staged.snapshot())
                .map_err(|_| CommitError::Unavailable)?;
        }

        publish(&live, staged);
        // A discovery that raced a management commit must take fresh inputs.
        changes.forwards.clear();
        changes.bindings.clear();
        live.generation.fetch_add(1, Ordering::Relaxed);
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
