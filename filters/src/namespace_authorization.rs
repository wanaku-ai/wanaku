use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use bytes::Bytes;
use praxis_filter::{
    BodyAccess, BodyMode, FilterAction, FilterError, HttpFilter, HttpFilterContext, TlsPeerIdentity,
};
use wanaku_infra::registry::RuntimeRegistry;
use wanaku_types::metadata::VIRTUAL_NAMESPACE_METADATA_KEY;
use wanaku_types::registry::{NamespaceRegistry, validate_namespace_name};

const FILTER: &str = "wanaku_namespace_authorization";

/// Request-local authorization, issued after routing and certificate verification.
#[derive(Clone)]
pub struct NamespaceAuthorization {
    namespace: String,
    peer: Arc<TlsPeerIdentity>,
    grants: Arc<HashSet<String>>,
}

impl NamespaceAuthorization {
    #[must_use]
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    #[must_use]
    pub fn peer_digest(&self) -> &[u8] {
        &self.peer.cert_digest
    }

    #[must_use]
    pub fn permits(&self, namespace: &str) -> bool {
        self.grants.contains(namespace)
    }
}

pub(crate) fn catalog_entry_allowed(
    authorization: Option<&NamespaceAuthorization>,
    namespace: &str,
    entry_namespace: Option<&str>,
) -> bool {
    authorization.is_none_or(|decision| {
        decision.namespace() == namespace
            && (!namespace.starts_with("virtual-ns/")
                || entry_namespace.is_some_and(|member| decision.permits(member)))
    })
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    grants: HashMap<String, HashSet<String>>,
}

pub struct NamespaceAuthorizationFilter {
    grants: HashMap<String, Arc<HashSet<String>>>,
}

impl NamespaceAuthorizationFilter {
    pub fn from_config(config: &serde_yaml::Value) -> Result<Box<dyn HttpFilter>, FilterError> {
        let config: Config = praxis_filter::parse_filter_config(FILTER, config)?;
        let mut grants = HashMap::new();
        for (digest, namespaces) in config.grants {
            if !valid_digest(&digest) {
                return Err(
                    "namespace grants require a lowercase hexadecimal certificate digest".into(),
                );
            }
            for namespace in &namespaces {
                validate_namespace_name(
                    namespace.strip_prefix("virtual-ns/").unwrap_or(namespace),
                )?;
            }
            grants.insert(digest, Arc::new(namespaces));
        }
        Ok(Box::new(Self { grants }))
    }

    fn authorize(&self, ctx: &HttpFilterContext<'_>) -> Option<NamespaceAuthorization> {
        let namespace = ctx.get_metadata(crate::NAMESPACE_METADATA_KEY)?;
        let peer = ctx.peer_identity.as_ref()?;
        let grants = self.grants.get(&peer.hex_digest())?;
        if !grants.contains(namespace) {
            return None;
        }
        if let Some(group) = ctx.get_metadata(VIRTUAL_NAMESPACE_METADATA_KEY) {
            let group_route = format!("virtual-ns/{group}");
            if !grants.contains(&group_route) {
                return None;
            }
            let registry = ctx.extensions.get::<RuntimeRegistry>()?;
            if namespace == group_route {
                if !registry.get_namespace(group)?.is_virtual()
                    || registry
                        .virtual_members(group)
                        .iter()
                        .any(|member| !grants.contains(member))
                {
                    return None;
                }
            } else if !registry.resolve_virtual_member(group, namespace) {
                return None;
            }
        } else if namespace.starts_with("virtual-ns/") {
            return None;
        }

        Some(NamespaceAuthorization {
            namespace: namespace.to_owned(),
            peer: Arc::clone(peer),
            grants: Arc::clone(grants),
        })
    }
}

fn valid_digest(digest: &str) -> bool {
    !digest.is_empty()
        && digest.len().is_multiple_of(2)
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

#[async_trait::async_trait]
impl HttpFilter for NamespaceAuthorizationFilter {
    fn name(&self) -> &'static str {
        FILTER
    }

    fn request_body_access(&self) -> BodyAccess {
        BodyAccess::ReadOnly
    }

    fn request_body_mode(&self) -> BodyMode {
        BodyMode::StreamBuffer { max_bytes: None }
    }

    async fn on_request(
        &self,
        _ctx: &mut HttpFilterContext<'_>,
    ) -> Result<FilterAction, FilterError> {
        Ok(FilterAction::Continue)
    }

    async fn on_request_body(
        &self,
        ctx: &mut HttpFilterContext<'_>,
        _body: &mut Option<Bytes>,
        end_of_stream: bool,
    ) -> Result<FilterAction, FilterError> {
        if !end_of_stream || ctx.get_metadata(crate::MCP_METHOD_KEY).is_none() {
            return Ok(FilterAction::Continue);
        }
        ctx.extensions.remove::<NamespaceAuthorization>();
        if let Some(authorization) = self.authorize(ctx) {
            ctx.extensions.insert(authorization);
            return Ok(FilterAction::Continue);
        }
        let id = crate::response::json_rpc_id_from_metadata(ctx.get_metadata(crate::MCP_ID_KEY));
        Ok(crate::response::json_rpc_error(
            &id,
            -32001,
            "namespace access denied",
        ))
    }
}
