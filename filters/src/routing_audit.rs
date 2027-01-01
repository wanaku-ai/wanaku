use std::time::Instant;

use praxis_filter::{FilterAction, HttpFilterContext};
use wanaku_types::audit::{
    AuditCategory, AuditDecision, AuditEvent, AuditHandle, AuditStore,
    add_mcp_request_context_with_id,
};
use wanaku_types::wasm::HostErrorKind;

/// Return the auditable MCP target. Resource requests use the pinned registry name
/// because the requested URI can contain values substituted into a template.
#[must_use]
pub fn audit_target<'a>(ctx: &'a HttpFilterContext<'_>, operation: &str) -> Option<&'a str> {
    if operation == crate::RESOURCES_READ {
        ctx.extensions
            .get::<crate::resource_read::ResourceResolution>()
            .and_then(crate::resource_read::ResourceResolution::audit_target)
    } else {
        ctx.get_metadata(crate::MCP_NAME_KEY)
    }
}

/// Metadata-only evidence for one dispatch. Use registry IDs for destinations.
pub(crate) struct RoutingAudit {
    store: AuditHandle,
    event: AuditEvent,
    start: Instant,
}

impl RoutingAudit {
    pub(crate) fn start(
        ctx: &HttpFilterContext<'_>,
        operation: &'static str,
        target: Option<&str>,
        upstream_id: Option<&str>,
        destination_kind: &'static str,
    ) -> Option<Self> {
        let store = ctx.extensions.get::<AuditHandle>()?.clone();
        let mut event = AuditEvent::new(
            AuditCategory::Routing,
            AuditDecision::Observed,
            operation,
            "dispatch_succeeded",
            "MCP dispatch completed.",
        );
        event.namespace = Some(
            ctx.get_metadata(wanaku_types::NAMESPACE_METADATA_KEY)
                .unwrap_or(wanaku_types::registry::DEFAULT_NAMESPACE)
                .to_owned(),
        );
        event.target = target.map(str::to_owned);
        event.attribute_to(ctx.extensions.get());
        event.upstream_id = upstream_id.map(str::to_owned);
        event.attributes.insert(
            "destination_kind".to_owned(),
            serde_json::json!(destination_kind),
        );
        add_mcp_request_context_with_id(&mut event, None, ctx.request_id());
        if let Some(execution) = ctx.extensions.get::<wanaku_types::audit::McpExecutionId>() {
            execution.attach(&mut event, ctx.request_id());
        }
        Some(Self {
            store,
            event,
            start: Instant::now(),
        })
    }

    pub(crate) fn record_terminal(
        ctx: &HttpFilterContext<'_>,
        operation: &'static str,
        category: &'static str,
    ) {
        let audit = Self::start(
            ctx,
            operation,
            audit_target(ctx, operation),
            None,
            "unresolved",
        );
        if let Some(audit) = audit {
            audit.record(Some(("routing_rejected", serde_json::json!(category))));
        }
    }

    pub(crate) fn finish(
        audit: Option<Self>,
        error: Option<HostErrorKind>,
        application_error: bool,
    ) {
        let Some(audit) = audit else {
            return;
        };
        let failure = if error.is_some() || application_error {
            let reason = if audit.event.upstream_id.is_some() {
                "upstream_failure"
            } else {
                "local_dispatch_failure"
            };
            let category = error.map_or_else(
                || serde_json::json!("application_error"),
                |kind| serde_json::json!(kind),
            );
            Some((reason, category))
        } else {
            None
        };
        audit.record(failure);
    }

    pub(crate) fn reject(
        audit: Option<Self>,
        action: FilterAction,
        category: &'static str,
    ) -> FilterAction {
        if let Some(audit) = audit {
            audit.record(Some(("routing_rejected", serde_json::json!(category))));
        }
        action
    }

    fn record(mut self, failure: Option<(&'static str, serde_json::Value)>) {
        self.event.duration_ms = u64::try_from(self.start.elapsed().as_millis()).ok();
        if let Some((reason, category)) = failure {
            self.event.decision = AuditDecision::Error;
            self.event.reason_code = reason.to_owned();
            self.event.explanation = "MCP routing failed.".to_owned();
            self.event
                .attributes
                .insert("error_category".to_owned(), category);
        }
        self.store.record(self.event);
    }
}
