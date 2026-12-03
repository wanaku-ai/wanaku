use praxis_filter::HttpFilterContext;
use wanaku_infra::registry::RuntimeRegistry;
use wanaku_types::interactions::{InMemoryInteractionStore, Interaction, InteractionOwner};
use wanaku_types::registry::{ToolEntry, ToolRegistry, validate_namespace_name};

/// Data access allowed within one request's resolved namespace.
#[derive(Clone, Default)]
pub struct AuthorizedScope {
    namespace: Option<String>,
    owner: Option<InteractionOwner>,
}

impl AuthorizedScope {
    pub(crate) fn from_request(ctx: &HttpFilterContext<'_>) -> Self {
        Self::new(
            ctx.get_metadata(wanaku_types::NAMESPACE_METADATA_KEY),
            ctx.peer_identity
                .as_ref()
                .map(|peer| peer.cert_digest.as_slice()),
        )
    }

    /// Use the namespace resolved by the router and the verified TLS peer digest.
    #[must_use]
    pub fn new(namespace: Option<&str>, peer_digest: Option<&[u8]>) -> Self {
        let namespace = namespace.filter(|name| {
            validate_namespace_name(name.strip_prefix("virtual-ns/").unwrap_or(name)).is_ok()
        });
        Self {
            namespace: namespace.map(str::to_owned),
            owner: namespace
                .zip(peer_digest)
                .and_then(|(namespace, digest)| InteractionOwner::new(namespace, digest)),
        }
    }

    pub(crate) fn namespace(&self) -> Option<&str> {
        self.namespace.as_deref()
    }

    pub(crate) fn tools(&self, registry: &RuntimeRegistry) -> Vec<ToolEntry> {
        self.namespace().map_or_else(Vec::new, |namespace| {
            registry.list_tools_in_namespace(namespace)
        })
    }

    pub(crate) fn tool(&self, registry: &RuntimeRegistry, name: &str) -> Option<ToolEntry> {
        let namespace = self.namespace()?;
        let Some(group) = namespace.strip_prefix("virtual-ns/") else {
            return registry.get_tool_in_namespace(namespace, name);
        };
        let (member, local_name) = name.split_once('/')?;
        if !registry.resolve_virtual_member(group, member) {
            return None;
        }
        let mut tool = registry.get_tool_in_namespace(member, local_name)?;
        name.clone_into(&mut tool.name);
        Some(tool)
    }

    pub(crate) fn history(
        &self,
        store: &InMemoryInteractionStore,
        conversation_id: &str,
    ) -> Vec<Interaction> {
        let Some(owner) = &self.owner else {
            return Vec::new();
        };
        store.get_by_conversation_id(owner, conversation_id)
    }
}

/// A request-local capability supplied by trusted pipeline code for one tool copy.
#[derive(Clone, Debug)]
pub struct ToolCopyGrant {
    pub evaluator: String,
    pub source_namespace: String,
    pub tool_name: String,
    pub target_namespace: String,
}
