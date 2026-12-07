use bytes::Bytes;
use praxis_filter::{
    BodyAccess, BodyMode, FilterAction, FilterError, HttpFilter, HttpFilterContext,
};
use wanaku_infra::registry::RuntimeRegistry;
use wanaku_types::authorization::ExternalAuthorization;
use wanaku_types::metadata::VIRTUAL_NAMESPACE_METADATA_KEY;
use wanaku_types::registry::NamespaceRegistry;

const FILTER: &str = "wanaku_namespace_authorization";

/// Request-local authorization, issued after checking the routed namespace against external grants.
#[derive(Clone)]
pub struct NamespaceAuthorization {
    namespace: String,
    external: ExternalAuthorization,
}

impl NamespaceAuthorization {
    #[must_use]
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    #[must_use]
    pub fn principal(&self) -> &str {
        self.external.principal()
    }

    #[must_use]
    pub fn permits(&self, namespace: &str) -> bool {
        self.external.permits(namespace)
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
struct Config {}

pub struct NamespaceAuthorizationFilter;

impl NamespaceAuthorizationFilter {
    pub fn from_config(config: &serde_yaml::Value) -> Result<Box<dyn HttpFilter>, FilterError> {
        praxis_filter::parse_filter_config::<Config>(FILTER, config)?;
        Ok(Box::new(Self))
    }

    fn authorize(ctx: &HttpFilterContext<'_>) -> Option<NamespaceAuthorization> {
        let namespace = ctx.get_metadata(crate::NAMESPACE_METADATA_KEY)?;
        let external = ctx.extensions.get::<ExternalAuthorization>()?;
        if !external.permits(namespace) {
            return None;
        }
        if let Some(group) = ctx.get_metadata(VIRTUAL_NAMESPACE_METADATA_KEY) {
            let group_route = format!("virtual-ns/{group}");
            if !external.permits(&group_route) {
                return None;
            }
            let registry = ctx.extensions.get::<RuntimeRegistry>()?;
            if namespace == group_route {
                if !registry.get_namespace(group)?.is_virtual()
                    || registry
                        .virtual_members(group)
                        .iter()
                        .any(|member| !external.permits(member))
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
            external: external.clone(),
        })
    }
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
        if let Some(authorization) = Self::authorize(ctx) {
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
