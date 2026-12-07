#![cfg_attr(
    feature = "openapi",
    allow(
        clippy::large_stack_frames,
        reason = "utoipa::ToSchema derive generates large stack frames"
    )
)]

use std::collections::VecDeque;
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Interaction {
    pub epoch_ms: u64,
    pub path: String,
    pub conversation_id: Option<String>,
    pub completion_id: Option<String>,
    pub model: Option<String>,
    pub request_body: serde_json::Value,
    pub response_body: serde_json::Value,
    pub status_code: u16,
    pub duration_ms: u64,
}

/// Owner of retained conversation data, established by the request pipeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InteractionOwner {
    namespace: String,
    principal: String,
}

impl InteractionOwner {
    /// The principal must come from the trusted external authorization context.
    #[must_use]
    pub fn new(namespace: &str, principal: &str) -> Option<Self> {
        crate::registry::validate_namespace_name(namespace).ok()?;
        if principal.trim().is_empty() {
            return None;
        }
        Some(Self {
            namespace: namespace.to_owned(),
            principal: principal.to_owned(),
        })
    }
}

pub trait InteractionStore: Send + Sync {
    fn record(&self, interaction: Interaction);
    fn list(&self) -> Vec<Interaction>;
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool;
    fn clear(&self);
}

#[derive(Clone)]
pub struct InMemoryInteractionStore {
    interactions: Arc<RwLock<VecDeque<StoredInteraction>>>,
    capacity: usize,
}

struct StoredInteraction {
    interaction: Interaction,
    owner: Option<InteractionOwner>,
}

impl InMemoryInteractionStore {
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            interactions: Arc::new(RwLock::new(VecDeque::with_capacity(capacity))),
            capacity,
        }
    }

    pub fn record_scoped(&self, interaction: Interaction, owner: Option<InteractionOwner>) {
        match self.interactions.write() {
            Ok(mut store) => {
                if store.len() >= self.capacity {
                    store.pop_front();
                }
                store.push_back(StoredInteraction { interaction, owner });
            }
            Err(e) => {
                tracing::warn!("interaction store write lock poisoned, dropping record: {e}");
            }
        }
    }

    #[must_use]
    pub fn get_by_conversation_id(
        &self,
        owner: &InteractionOwner,
        conversation_id: &str,
    ) -> Vec<Interaction> {
        match self.interactions.read() {
            Ok(store) => store
                .iter()
                .filter(|entry| {
                    entry.owner.as_ref() == Some(owner)
                        && entry.interaction.conversation_id.as_deref() == Some(conversation_id)
                })
                .map(|entry| entry.interaction.clone())
                .collect(),
            Err(e) => {
                tracing::warn!("interaction store read lock poisoned: {e}");
                Vec::new()
            }
        }
    }
}

impl InteractionStore for InMemoryInteractionStore {
    fn record(&self, interaction: Interaction) {
        self.record_scoped(interaction, None);
    }

    fn list(&self) -> Vec<Interaction> {
        match self.interactions.read() {
            Ok(store) => store
                .iter()
                .map(|entry| entry.interaction.clone())
                .collect(),
            Err(e) => {
                tracing::warn!("interaction store read lock poisoned: {e}");
                Vec::new()
            }
        }
    }

    fn len(&self) -> usize {
        match self.interactions.read() {
            Ok(store) => store.len(),
            Err(e) => {
                tracing::warn!("interaction store read lock poisoned: {e}");
                0
            }
        }
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn clear(&self) {
        match self.interactions.write() {
            Ok(mut store) => store.clear(),
            Err(e) => {
                tracing::warn!("interaction store write lock poisoned, cannot clear: {e}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_interaction() -> Interaction {
        Interaction {
            epoch_ms: 1000,
            path: "/test".to_owned(),
            request_body: serde_json::json!({"prompt": "hello"}),
            response_body: serde_json::json!({"response": "hi"}),
            status_code: 200,
            duration_ms: 42,
            conversation_id: Some("wk-test1234".to_owned()),
            completion_id: Some("chatcmpl-1".to_owned()),
            model: Some("llama3.2".to_owned()),
        }
    }

    #[test]
    fn store_and_retrieve() {
        let store = InMemoryInteractionStore::new(10);
        store.record(sample_interaction());

        assert_eq!(store.len(), 1);
        let items = store.list();
        assert_eq!(items[0].path, "/test");
        assert_eq!(items[0].completion_id.as_deref(), Some("chatcmpl-1"));
        assert_eq!(items[0].model.as_deref(), Some("llama3.2"));
    }

    #[test]
    fn ring_buffer_evicts_oldest() {
        let store = InMemoryInteractionStore::new(2);
        for i in 0..3 {
            store.record(Interaction {
                epoch_ms: i,
                path: format!("/req-{i}"),
                request_body: serde_json::Value::Null,
                response_body: serde_json::Value::Null,
                status_code: 200,
                duration_ms: 0,
                conversation_id: None,
                completion_id: None,
                model: None,
            });
        }

        assert_eq!(store.len(), 2);
        let items = store.list();
        assert_eq!(items[0].path, "/req-1");
        assert_eq!(items[1].path, "/req-2");
    }

    #[test]
    fn get_by_conversation_id_filters() {
        let store = InMemoryInteractionStore::new(10);
        let owner = InteractionOwner::new("tenant-a", "alice").unwrap();
        let other_actor = InteractionOwner::new("tenant-a", "bob").unwrap();
        let other_namespace = InteractionOwner::new("tenant-b", "alice").unwrap();
        for (record_owner, id, epoch_ms) in [
            (Some(&owner), "wk-abc", 1),
            (Some(&owner), "wk-xyz", 2),
            (Some(&owner), "wk-abc", 3),
            (None, "wk-abc", 4),
            (Some(&other_actor), "wk-abc", 5),
            (Some(&other_namespace), "wk-abc", 6),
        ] {
            store.record_scoped(
                Interaction {
                    conversation_id: Some(id.to_owned()),
                    epoch_ms,
                    ..sample_interaction()
                },
                record_owner.cloned(),
            );
        }

        let abc = store.get_by_conversation_id(&owner, "wk-abc");
        assert_eq!(abc.len(), 2);
        assert_eq!(abc[0].epoch_ms, 1);
        assert_eq!(abc[1].epoch_ms, 3);

        assert_eq!(store.get_by_conversation_id(&owner, "wk-xyz").len(), 1);
        assert!(store.get_by_conversation_id(&owner, "wk-none").is_empty());
    }

    #[test]
    fn clear_empties_store() {
        let store = InMemoryInteractionStore::new(10);
        store.record(Interaction {
            epoch_ms: 0,
            path: "/test".to_owned(),
            request_body: serde_json::Value::Null,
            response_body: serde_json::Value::Null,
            status_code: 200,
            duration_ms: 0,
            conversation_id: None,
            completion_id: None,
            model: None,
        });

        store.clear();
        assert!(store.is_empty());
    }
}
