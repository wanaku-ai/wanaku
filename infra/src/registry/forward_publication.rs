use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, RwLockWriteGuard, Weak};

use dashmap::DashMap;
use wanaku_types::registry::{
    DEFAULT_NAMESPACE, ForwardEntry, ForwardRegistry, PromptEntry, ResourceEntry, ToolEntry,
    inject_request_id_arg,
};

use super::{EntryKey, ForwardAdmission, RuntimeRegistry};

/// An in-flight discovery request captured before contacting an upstream.
pub struct ForwardDiscoveryRequest {
    registry: RuntimeRegistry,
    target: ForwardEntry,
    previous: Option<ForwardEntry>,
    generation: Arc<()>,
    bindings: HashMap<String, Arc<()>>,
}

impl ForwardDiscoveryRequest {
    /// Registry that supplied this request's configuration and identity.
    #[must_use]
    pub const fn registry(&self) -> &RuntimeRegistry {
        &self.registry
    }

    /// Configuration to use for discovery.
    #[must_use]
    pub const fn target(&self) -> &ForwardEntry {
        &self.target
    }

    /// Stored registration that a registration request would replace.
    #[must_use]
    pub const fn previous(&self) -> Option<&ForwardEntry> {
        self.previous.as_ref()
    }
}

/// A complete set of validated capabilities from discovery.
pub struct ForwardCapabilities {
    pub tools: Vec<ToolEntry>,
    pub resources: Vec<ResourceEntry>,
    pub prompts: Vec<PromptEntry>,
}

/// The identity and capabilities from a complete discovery.
pub struct DiscoveredForward {
    pub server_info: Option<wanaku_types::registry::McpServerInfo>,
    pub capabilities: ForwardCapabilities,
}

/// The stored forward and the number of entries published in its inventory.
#[derive(Debug)]
pub struct PublishedForwardUpdate {
    pub forward: ForwardEntry,
    pub counts: PublishedCounts,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PublishedCounts {
    pub tools: usize,
    pub resources: usize,
    pub prompts: usize,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ForwardPublicationError {
    #[error("forward already exists: {0}")]
    AlreadyExists(String),
    #[error("forward changed during discovery: {0}")]
    Stale(String),
    #[error("{0}")]
    InvalidNamespace(String),
    #[error("{0}")]
    ReplacementFailed(String),
}

/// The capability entries and forward records visible at one publication boundary.
pub struct ForwardInventorySnapshot {
    pub tools: Vec<ToolEntry>,
    pub resources: Vec<ResourceEntry>,
    pub prompts: Vec<PromptEntry>,
    pub forwards: Vec<ForwardEntry>,
}

/// Forward configuration captured with the capability selected for a request.
#[derive(Clone)]
pub struct ForwardInvocation {
    pub forward: ForwardEntry,
    pub admission: ForwardAdmission,
}

impl ForwardInvocation {
    pub(super) fn new(forward: ForwardEntry) -> Self {
        Self {
            forward,
            admission: ForwardAdmission::default(),
        }
    }

    pub(super) fn close_admission(&self) {
        *self.admission.closed() = true;
    }
}

impl RuntimeRegistry {
    pub(super) fn lock_forward_publication(&self) -> RwLockWriteGuard<'_, ()> {
        self.forward_publication
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn read_forward_publication<T>(&self, read: impl FnOnce() -> T) -> T {
        let _publication = self
            .forward_publication
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        read()
    }

    /// Capture all capability kinds and their forward records in one read.
    #[must_use]
    pub fn forward_inventory_snapshot(&self) -> ForwardInventorySnapshot {
        self.read_forward_publication(|| ForwardInventorySnapshot {
            tools: self.collect_tools(),
            resources: self.collect_resources(),
            prompts: self.collect_prompts(),
            forwards: self.collect_forwards(),
        })
    }

    pub(super) fn collect_tools(&self) -> Vec<ToolEntry> {
        self.tools
            .iter()
            .map(|entry| entry.value().clone())
            .collect()
    }

    pub(super) fn collect_resources(&self) -> Vec<ResourceEntry> {
        self.resources
            .iter()
            .map(|entry| entry.value().clone())
            .collect()
    }

    pub(super) fn collect_prompts(&self) -> Vec<PromptEntry> {
        self.prompts
            .iter()
            .map(|entry| entry.value().clone())
            .collect()
    }

    pub(super) fn collect_forwards(&self) -> Vec<ForwardEntry> {
        self.forwards
            .iter()
            .map(|entry| entry.forward.clone())
            .collect()
    }

    fn forward_invocation(&self, owner: Option<&str>) -> Option<ForwardInvocation> {
        self.forwards.get(owner?).map(|entry| entry.value().clone())
    }

    /// Resolve an enabled tool and its owning forward from the same publication.
    pub fn resolve_tool(
        &self,
        namespace: &str,
        name: &str,
    ) -> Option<(ToolEntry, Option<ForwardInvocation>)> {
        self.read_forward_publication(|| {
            let tool = self.tools.get(&super::entry_key(namespace, name))?;
            tool.enabled.then(|| {
                (
                    tool.value().clone(),
                    self.forward_invocation(tool.forward_id.as_deref()),
                )
            })
        })
    }

    /// Resolve an enabled prompt and its owning forward from the same publication.
    pub fn resolve_prompt(
        &self,
        namespace: &str,
        name: &str,
    ) -> Option<(PromptEntry, Option<ForwardInvocation>)> {
        self.read_forward_publication(|| {
            let prompt = self.prompts.get(&super::entry_key(namespace, name))?;
            prompt.enabled.then(|| {
                (
                    prompt.value().clone(),
                    self.forward_invocation(prompt.forward_id.as_deref()),
                )
            })
        })
    }

    /// Select an enabled resource by location or template and capture its owner.
    /// The predicate runs under the publication read lock and must only inspect the entry.
    pub fn resolve_resource(
        &self,
        namespace: &str,
        mut matches: impl FnMut(&ResourceEntry) -> bool,
    ) -> Option<(ResourceEntry, Option<ForwardInvocation>)> {
        self.read_forward_publication(|| {
            let resource = match namespace.strip_prefix("virtual-ns/") {
                Some(name) => self.virtual_resources(name).into_iter().find(matches),
                None => self.resources.iter().find_map(|entry| {
                    (entry.key().0 == namespace && entry.enabled && matches(entry.value()))
                        .then(|| entry.value().clone())
                }),
            }?;
            let forward = self.forward_invocation(resource.forward_id.as_deref());
            Some((resource, forward))
        })
    }
}

/// Track tokens for live discovery requests.
/// Remove a discovery token on mutation, including changes that restore identical values.
#[derive(Clone, Default)]
pub(super) struct ForwardChanges {
    pub(super) forwards: HashMap<String, Weak<()>>,
    pub(super) bindings: HashMap<String, Weak<()>>,
}

fn capture(changes: &mut HashMap<String, Weak<()>>, id: &str) -> Arc<()> {
    if let Some(generation) = changes.get(id).and_then(Weak::upgrade) {
        return generation;
    }
    let generation = Arc::new(());
    changes.insert(id.to_owned(), Arc::downgrade(&generation));
    generation
}

fn is_current(changes: &HashMap<String, Weak<()>>, id: &str, generation: &Arc<()>) -> bool {
    changes
        .get(id)
        .is_some_and(|current| current.ptr_eq(&Arc::downgrade(generation)))
}

impl ForwardChanges {
    fn is_current(&self, request: &ForwardDiscoveryRequest) -> bool {
        is_current(&self.forwards, &request.target.name, &request.generation)
            && request
                .bindings
                .iter()
                .all(|(id, generation)| is_current(&self.bindings, id, generation))
    }
    fn request(
        &mut self,
        registry: &RuntimeRegistry,
        target: ForwardEntry,
        previous: Option<ForwardEntry>,
    ) -> ForwardDiscoveryRequest {
        self.forwards.retain(|_, token| token.strong_count() > 0);
        self.bindings.retain(|_, token| token.strong_count() > 0);
        let generation = capture(&mut self.forwards, &target.name);
        let bindings = target
            .credential_bindings
            .values()
            .map(|id| (id.clone(), capture(&mut self.bindings, id)))
            .collect();
        ForwardDiscoveryRequest {
            registry: registry.clone(),
            target,
            previous,
            generation,
            bindings,
        }
    }
}

impl RuntimeRegistry {
    /// Capture the current forward configuration and relevant binding identities
    /// for refresh. The registry releases the lock before returning the request.
    pub fn begin_forward_refresh(&self, name: &str) -> Option<ForwardDiscoveryRequest> {
        let mut changes = self.lock_namespaces();
        let target = self.get_forward(name)?;
        Some(changes.request(self, target, None))
    }

    /// Capture the state required to create or replace a forward. The candidate
    /// remains outside the registry until a prepared result is published.
    /// A replacement of a static forward stays static, so it does not persist
    /// and `wanaku.yaml` still decides it at the next startup.
    pub fn begin_forward_registration(
        &self,
        mut target: ForwardEntry,
        replace: bool,
    ) -> Result<ForwardDiscoveryRequest, ForwardPublicationError> {
        let mut changes = self.lock_namespaces();
        self.validate_concrete_namespace(namespace(&target))
            .map_err(ForwardPublicationError::InvalidNamespace)?;
        let previous = self.get_forward(&target.name);
        if previous.is_some() && !replace {
            return Err(ForwardPublicationError::AlreadyExists(target.name));
        }
        target.is_static = previous.as_ref().is_some_and(|forward| forward.is_static);
        Ok(changes.request(self, target, previous))
    }

    /// Conditionally publish a prepared discovery result. Validation, capability
    /// replacement, and the status write share one lock with configuration writes
    /// and removal. A failed refresh retains the inventory, and a failed
    /// replacement retains both the previous inventory and registration.
    pub fn publish_forward_discovery(
        &self,
        request: ForwardDiscoveryRequest,
        result: Result<DiscoveredForward, String>,
    ) -> Result<PublishedForwardUpdate, ForwardPublicationError> {
        let mut changes = self.lock_namespaces();
        if !changes.is_current(&request) {
            return Err(ForwardPublicationError::Stale(request.target.name));
        }
        let mut target = request.target;
        let namespace = namespace(&target).to_owned();
        self.validate_concrete_namespace(&namespace)
            .map_err(ForwardPublicationError::InvalidNamespace)?;

        let _persistence_guard = self.lock_persistence();
        target.namespace = Some(namespace);
        let counts =
            self.apply_discovery_result(&mut target, result, request.previous.is_some())?;
        changes.forwards.remove(&target.name);
        self.persist_locked();
        Ok(PublishedForwardUpdate {
            forward: target,
            counts,
        })
    }

    fn apply_discovery_result(
        &self,
        target: &mut ForwardEntry,
        result: Result<DiscoveredForward, String>,
        replacing: bool,
    ) -> Result<PublishedCounts, ForwardPublicationError> {
        match result {
            Ok(discovered) => Ok(self.replace_forward_capabilities(target, discovered)),
            Err(message) if replacing => Err(ForwardPublicationError::ReplacementFailed(message)),
            Err(message) => {
                target.available = false;
                target.status_message = Some(message);
                let _publication = self.lock_forward_publication();
                self.insert_forward(target.clone());
                Ok(PublishedCounts::default())
            }
        }
    }

    pub(super) fn remove_forward_capabilities(&self, forward_id: &str) {
        self.tools
            .retain(|_, entry| entry.forward_id.as_deref() != Some(forward_id));
        self.resources
            .retain(|_, entry| entry.forward_id.as_deref() != Some(forward_id));
        self.prompts
            .retain(|_, entry| entry.forward_id.as_deref() != Some(forward_id));
    }

    fn replace_forward_capabilities(
        &self,
        target: &mut ForwardEntry,
        discovered: DiscoveredForward,
    ) -> PublishedCounts {
        let forward_id = &target.name;
        let namespace = namespace(target);
        let capabilities = discovered.capabilities;
        let mut skipped = Vec::new();
        let tools = self.prepare_tools(forward_id, namespace, capabilities.tools, &mut skipped);
        #[cfg(test)]
        super::tests::reach_enablement_stage(super::tests::EnablementStage::AfterSnapshot);
        let resources =
            self.prepare_resources(forward_id, namespace, capabilities.resources, &mut skipped);
        let prompts =
            self.prepare_prompts(forward_id, namespace, capabilities.prompts, &mut skipped);
        target.status_message = skipped_status(namespace, &skipped);
        target.server_info = discovered.server_info;
        target.available = true;
        let _publication = self.lock_forward_publication();
        #[cfg(test)]
        super::tests::reach_enablement_stage(super::tests::EnablementStage::BeforeApply);
        let counts = PublishedCounts {
            tools: tools.apply(&self.tools),
            resources: resources.apply(&self.resources),
            prompts: prompts.apply(&self.prompts),
        };
        self.insert_forward(target.clone());
        counts
    }

    /// Prepares the discovered tools of a forward for publication.
    fn prepare_tools(
        &self,
        forward_id: &str,
        namespace: &str,
        tools: Vec<ToolEntry>,
        skipped: &mut Vec<String>,
    ) -> InventoryUpdate<ToolEntry> {
        let inject = self.inject_request_id.load(Ordering::Relaxed);
        Inventory::new(&self.tools, "tool", forward_id, namespace).prepare(
            tools,
            skipped,
            |tool| (&tool.name, tool.forward_id.as_deref(), tool.enabled),
            |tool, enabled| {
                tool.forward_id = Some(forward_id.to_owned());
                tool.namespace = Some(namespace.to_owned());
                tool.enabled = enabled;
                if inject {
                    inject_request_id_arg(&mut tool.input_schema);
                }
            },
        )
    }

    /// Prepares the discovered resources of a forward for publication.
    fn prepare_resources(
        &self,
        forward_id: &str,
        namespace: &str,
        resources: Vec<ResourceEntry>,
        skipped: &mut Vec<String>,
    ) -> InventoryUpdate<ResourceEntry> {
        Inventory::new(&self.resources, "resource", forward_id, namespace).prepare(
            resources,
            skipped,
            |resource| {
                (
                    &resource.name,
                    resource.forward_id.as_deref(),
                    resource.enabled,
                )
            },
            |resource, enabled| {
                resource.forward_id = Some(forward_id.to_owned());
                resource.namespace = Some(namespace.to_owned());
                resource.enabled = enabled;
            },
        )
    }

    /// Prepares the discovered prompts of a forward for publication.
    fn prepare_prompts(
        &self,
        forward_id: &str,
        namespace: &str,
        prompts: Vec<PromptEntry>,
        skipped: &mut Vec<String>,
    ) -> InventoryUpdate<PromptEntry> {
        Inventory::new(&self.prompts, "prompt", forward_id, namespace).prepare(
            prompts,
            skipped,
            |prompt| (&prompt.name, prompt.forward_id.as_deref(), prompt.enabled),
            |prompt, enabled| {
                prompt.forward_id = Some(forward_id.to_owned());
                prompt.namespace = Some(namespace.to_owned());
                prompt.enabled = enabled;
            },
        )
    }
}

fn namespace(forward: &ForwardEntry) -> &str {
    forward.namespace.as_deref().unwrap_or(DEFAULT_NAMESPACE)
}

type InventoryMetadata<T> = fn(&T) -> (&str, Option<&str>, bool);

struct Inventory<'a, T> {
    entries: &'a DashMap<EntryKey, T>,
    kind: &'static str,
    forward_id: &'a str,
    namespace: &'a str,
}

impl<'a, T> Inventory<'a, T> {
    const fn new(
        entries: &'a DashMap<EntryKey, T>,
        kind: &'static str,
        forward_id: &'a str,
        namespace: &'a str,
    ) -> Self {
        Self {
            entries,
            kind,
            forward_id,
            namespace,
        }
    }

    /// The namespace mutex keeps owners and disabled overrides stable through commit.
    fn prepare(
        &self,
        incoming: Vec<T>,
        skipped: &mut Vec<String>,
        metadata: InventoryMetadata<T>,
        set_metadata: impl Fn(&mut T, bool),
    ) -> InventoryUpdate<T> {
        let mut disabled = HashSet::new();
        let mut removed = HashSet::new();
        for entry in self.entries {
            let (name, owner, enabled) = metadata(entry.value());
            if owner == Some(self.forward_id) {
                removed.insert(entry.key().clone());
                if !enabled {
                    disabled.insert(name.to_owned());
                }
            }
        }

        let mut inserted = Vec::with_capacity(incoming.len());
        for mut entry in incoming {
            let name = metadata(&entry).0;
            let key = super::entry_key(self.namespace, name);
            if self
                .entries
                .get(&key)
                .is_some_and(|existing| metadata(existing.value()).1 != Some(self.forward_id))
            {
                skipped.push(format!("{} {name}", self.kind));
                continue;
            }
            removed.remove(&key);
            let enabled = !disabled.contains(name);
            set_metadata(&mut entry, enabled);
            inserted.push((key, entry));
        }
        InventoryUpdate { removed, inserted }
    }
}

struct InventoryUpdate<T> {
    removed: HashSet<EntryKey>,
    inserted: Vec<(EntryKey, T)>,
}

impl<T> InventoryUpdate<T> {
    fn apply(self, entries: &DashMap<EntryKey, T>) -> usize {
        let count = self.inserted.len();
        for key in self.removed {
            entries.remove(&key);
        }
        for (key, entry) in self.inserted {
            entries.insert(key, entry);
        }
        count
    }
}

fn skipped_status(namespace: &str, skipped: &[String]) -> Option<String> {
    (!skipped.is_empty()).then(|| {
        format!(
            "skipped {} discovered entries because other owners already use the names in namespace {namespace}: {}",
            skipped.len(),
            skipped.join(", ")
        )
    })
}
