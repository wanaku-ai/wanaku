//! Request identity filter and the identity requirement of namespaces.
//!
//! The server puts `wanaku_identity` first on every HTTP listener, also with a
//! custom pipeline. The filter runs in the request-head phase, so the identity
//! is available before any body filter can answer or forward the request.

use std::sync::Arc;

use bytes::Bytes;
use praxis_filter::{
    FilterAction, FilterError, HttpFilter, HttpFilterContext, TrustedHeaderMutation,
};
use wanaku_infra::registry::RuntimeRegistry;
use wanaku_types::audit::{AuditCategory, AuditDecision, AuditEvent, AuditHandle, AuditStore as _};
use wanaku_types::identity::{RequestIdentity, TrustedProxyAdapter, identity_header_names};

/// Registered name of the identity filter.
pub const IDENTITY_FILTER: &str = "wanaku_identity";
/// Client message for a request that has no verified identity.
pub const IDENTITY_REQUIRED_MESSAGE: &str = "authentication required";

/// Options that the server sets for each listener.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IdentityFilterConfig {
    /// Reject each request that has no verified identity.
    pub required: bool,
    /// Keep the OAuth discovery and login routes public.
    pub oauth_routes: bool,
}

pub struct IdentityFilter {
    config: IdentityFilterConfig,
}

impl IdentityFilter {
    pub fn from_config(config: &serde_yaml::Value) -> Result<Box<dyn HttpFilter>, FilterError> {
        let config = praxis_filter::parse_filter_config(IDENTITY_FILTER, config)?;
        Ok(Box::new(Self { config }))
    }

    fn is_public(&self, request: &praxis_filter::Request) -> bool {
        let path = request.uri.path();
        is_cors_preflight(request)
            || (self.config.oauth_routes
                && (path.starts_with("/.well-known/")
                    || matches!(path, "/authorize" | "/token" | "/register")))
    }
}

/// Whether the request is a genuine CORS preflight.
#[must_use]
pub fn is_cors_preflight(request: &praxis_filter::Request) -> bool {
    request.method == http::Method::OPTIONS
        && request.headers.contains_key(http::header::ORIGIN)
        && request
            .headers
            .contains_key(http::header::ACCESS_CONTROL_REQUEST_METHOD)
}

#[async_trait::async_trait]
impl HttpFilter for IdentityFilter {
    fn name(&self) -> &'static str {
        IDENTITY_FILTER
    }

    fn runs_request_head(&self) -> bool {
        true
    }

    async fn on_request_head(
        &self,
        ctx: &mut HttpFilterContext<'_>,
    ) -> Result<FilterAction, FilterError> {
        // A nested WASM call already carries the identity of its parent request.
        if ctx.extensions.get::<RequestIdentity>().is_none()
            && let Some(identity) = ctx
                .extensions
                .get::<Arc<TrustedProxyAdapter>>()
                .and_then(|adapter| adapter.resolve(ctx.client_addr, &ctx.request.headers))
        {
            ctx.extensions.insert(identity);
        }
        // Praxis applies these mutations to the request before the next phase,
        // so no later filter and no upstream receives an identity header.
        ctx.pre_read_mutations.extend(
            identity_header_names(&ctx.request.headers)
                .into_iter()
                .map(TrustedHeaderMutation::Remove),
        );
        if self.config.required
            && ctx.extensions.get::<RequestIdentity>().is_none()
            && !self.is_public(ctx.request)
        {
            record_denial(ctx, "http", "request", None);
            return Ok(FilterAction::Reject(unauthorized()));
        }
        Ok(FilterAction::Continue)
    }

    async fn on_request(
        &self,
        _ctx: &mut HttpFilterContext<'_>,
    ) -> Result<FilterAction, FilterError> {
        Ok(FilterAction::Continue)
    }
}

/// An HTTP 401 response with a JSON body.
pub fn unauthorized() -> praxis_filter::Rejection {
    let body = serde_json::json!({"error": IDENTITY_REQUIRED_MESSAGE}).to_string();
    let mut response = crate::response::json_response(Bytes::from(body));
    response.status = http::StatusCode::UNAUTHORIZED.as_u16();
    response
}

/// Check the identity requirement of the namespaces that a request addresses.
///
/// Returns `true`, and records an audit event, when one of them requires an
/// identity that the request does not have.
#[must_use]
pub fn identity_missing(
    ctx: &HttpFilterContext<'_>,
    protocol: &str,
    operation: &str,
    namespace: &str,
    group: Option<&str>,
) -> bool {
    if ctx.extensions.get::<RequestIdentity>().is_some() {
        return false;
    }
    let required = ctx
        .extensions
        .get::<RuntimeRegistry>()
        .is_some_and(|registry| {
            std::iter::once(namespace)
                .chain(group)
                .any(|name| registry.requires_identity(name))
        });
    if required {
        record_denial(ctx, protocol, operation, Some(namespace));
    }
    required
}

fn record_denial(
    ctx: &HttpFilterContext<'_>,
    protocol: &str,
    operation: &str,
    namespace: Option<&str>,
) {
    tracing::debug!(
        operation,
        namespace,
        "request denied without a verified identity"
    );
    let Some(store) = ctx.extensions.get::<AuditHandle>() else {
        return;
    };
    let mut event = AuditEvent::new(
        AuditCategory::Decision,
        AuditDecision::Block,
        operation,
        "identity_required",
        "The request has no verified identity.",
    );
    event.protocol = protocol.to_owned();
    event.filter = Some(IDENTITY_FILTER.to_owned());
    event.namespace = namespace.map(str::to_owned);
    wanaku_types::audit::add_mcp_request_context_with_id(&mut event, None, ctx.request_id());
    if let Some(execution) = ctx.extensions.get::<wanaku_types::audit::McpExecutionId>() {
        execution.attach(&mut event, ctx.request_id());
    }
    store.record(event);
}
