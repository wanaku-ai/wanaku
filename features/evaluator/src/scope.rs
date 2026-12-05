use praxis_filter::HttpFilterContext;
use wanaku_filters::NamespaceAuthorization;
use wanaku_infra::registry::RuntimeRegistry;
use wanaku_types::interactions::{InMemoryInteractionStore, Interaction, InteractionOwner};
use wanaku_types::registry::{ToolEntry, ToolRegistry};

/// Data access allowed within one request's resolved namespace.
#[derive(Clone, Default)]
pub struct AuthorizedScope {
    namespace: Option<String>,
    owner: Option<InteractionOwner>,
    authorization: Option<NamespaceAuthorization>,
}

impl AuthorizedScope {
    pub(crate) fn from_request(ctx: &HttpFilterContext<'_>) -> Self {
        let Some(authorization) =
            ctx.extensions
                .get::<NamespaceAuthorization>()
                .filter(|decision| {
                    ctx.get_metadata(wanaku_types::NAMESPACE_METADATA_KEY)
                        == Some(decision.namespace())
                })
        else {
            return Self::default();
        };
        Self {
            namespace: Some(authorization.namespace().to_owned()),
            owner: InteractionOwner::new(authorization.namespace(), authorization.peer_digest()),
            authorization: Some(authorization.clone()),
        }
    }

    /// Supply an authorized concrete scope to a test that exercises the engine directly.
    #[cfg(any(test, feature = "test-util"))]
    #[must_use]
    pub fn new(namespace: Option<&str>, peer_digest: Option<&[u8]>) -> Self {
        let namespace =
            namespace.filter(|name| wanaku_types::registry::validate_namespace_name(name).is_ok());
        Self {
            namespace: namespace.map(str::to_owned),
            owner: namespace
                .zip(peer_digest)
                .and_then(|(namespace, digest)| InteractionOwner::new(namespace, digest)),
            authorization: None,
        }
    }

    pub(crate) fn namespace(&self) -> Option<&str> {
        self.namespace.as_deref()
    }

    pub(crate) fn tools(&self, registry: &RuntimeRegistry) -> Vec<ToolEntry> {
        self.namespace().map_or_else(Vec::new, |namespace| {
            registry
                .list_tools_in_namespace(namespace)
                .into_iter()
                .filter(|tool| {
                    !namespace.starts_with("virtual-ns/")
                        || tool
                            .namespace
                            .as_deref()
                            .is_some_and(|member| self.permits_member(member))
                })
                .collect()
        })
    }

    pub(crate) fn tool(&self, registry: &RuntimeRegistry, name: &str) -> Option<ToolEntry> {
        let namespace = self.namespace()?;
        let Some(group) = namespace.strip_prefix("virtual-ns/") else {
            return registry.get_tool_in_namespace(namespace, name);
        };
        let (member, local_name) = name.split_once('/')?;
        if !self.permits_member(member) || !registry.resolve_virtual_member(group, member) {
            return None;
        }
        let mut tool = registry.get_tool_in_namespace(member, local_name)?;
        name.clone_into(&mut tool.name);
        Some(tool)
    }

    fn permits_member(&self, member: &str) -> bool {
        self.authorization
            .as_ref()
            .is_some_and(|decision| decision.permits(member))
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
