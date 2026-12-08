use std::collections::HashMap;

use bytes::Bytes;
use praxis_filter::{FilterAction, FilterError, HttpFilterContext};
use tracing::{trace, warn};
use wanaku_infra::mcp_client::McpClientError;
use wanaku_infra::registry::{ForwardInvocation, RuntimeRegistry};
use wanaku_types::wasm::HostErrorKind;

use crate::credentials::{ForwardTarget, open_forward_exchange, start_forward_call};
use crate::routing_audit::RoutingAudit;

crate::body_filter_boilerplate!(ResourceReadFilter, "wanaku_resource_read");

/// Split a URI template into the literal text around its `{...}` variables.
/// Returns `None` when a variable is not closed.
fn template_literals(template: &str) -> Option<Vec<&str>> {
    let mut parts = Vec::new();
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        parts.push(&rest[..start]);
        let end = rest[start..].find('}')?;
        rest = &rest[start + end + 1..];
    }
    parts.push(rest);
    Some(parts)
}

fn matches_uri_template(template: &str, uri: &str) -> bool {
    let Some(parts) = template_literals(template) else {
        return false;
    };

    if parts.len() == 1 {
        return template == uri;
    }

    let mut pos = 0;
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        match uri[pos..].find(part) {
            Some(found) => {
                if i == 0 && found != 0 {
                    return false;
                }
                pos += found + part.len();
            }
            None => return false,
        }
    }

    if template.ends_with('}') {
        return pos <= uri.len();
    }

    pos == uri.len()
}

type ResourceSelection = (
    wanaku_types::registry::ResourceEntry,
    Option<ForwardInvocation>,
);

/// The result of resource selection before governance, including a missing entry.
#[derive(Clone)]
pub struct ResourceResolution {
    namespace: String,
    uri: String,
    selection: Option<ResourceSelection>,
}

impl ResourceResolution {
    /// Registered resource name for audit evidence. The requested URI can
    /// contain sensitive values substituted into its template.
    #[must_use]
    pub(crate) fn audit_target(&self) -> Option<&str> {
        self.selection
            .as_ref()
            .map(|(entry, _)| entry.name.as_str())
    }

    /// The same resource entry that the terminal filter will use for this URI.
    #[must_use]
    pub fn entry(
        &self,
        namespace: &str,
        uri: &str,
    ) -> Option<&wanaku_types::registry::ResourceEntry> {
        self.selection(namespace, uri).map(|(entry, _)| entry)
    }

    fn selection(&self, namespace: &str, uri: &str) -> Option<&ResourceSelection> {
        if self.namespace == namespace && self.uri == uri {
            self.selection.as_ref()
        } else {
            None
        }
    }
}

pub(crate) fn pin_resource(ctx: &mut HttpFilterContext<'_>, body: &Option<Bytes>) {
    let Some(namespace) = ctx.get_metadata(crate::NAMESPACE_METADATA_KEY) else {
        return;
    };
    let Some(uri) = crate::json_rpc::JsonRpcParams::parse(body).uri else {
        return;
    };
    let selection = ctx
        .extensions
        .get::<RuntimeRegistry>()
        .and_then(|registry| resolve_resource(registry, namespace, &uri));
    ctx.extensions.insert(ResourceResolution {
        namespace: namespace.to_owned(),
        uri,
        selection,
    });
}

/// Resolve the registry resource used for one exact requested URI.
///
/// The returned entry can use either an exact location or a URI template.
#[must_use]
pub fn find_resource_in_namespace(
    registry: &RuntimeRegistry,
    namespace: &str,
    uri: &str,
) -> Option<wanaku_types::registry::ResourceEntry> {
    resolve_resource(registry, namespace, uri).map(|(resource, _)| resource)
}

fn resolve_resource(
    registry: &RuntimeRegistry,
    namespace: &str,
    uri: &str,
) -> Option<ResourceSelection> {
    registry.resolve_resource(namespace, |resource| resource_matches(resource, uri))
}

fn resource_matches(resource: &wanaku_types::registry::ResourceEntry, uri: &str) -> bool {
    if resource.is_template() {
        matches_uri_template(&resource.location, uri)
    } else {
        resource.location == uri
    }
}

struct ParsedBody {
    id: serde_json::Value,
    uri: Option<String>,
    virtual_owner: Option<String>,
}

fn parse_body(body: &Option<Bytes>, json_rpc_id: serde_json::Value) -> ParsedBody {
    let uri = crate::json_rpc::JsonRpcParams::parse(body).uri;
    ParsedBody {
        id: json_rpc_id,
        uri,
        virtual_owner: None,
    }
}

/// Parse the `resources/read` body and read the resource URI. Returns the
/// response that ends the call when the URI is missing.
fn parse_request(
    ctx: &HttpFilterContext<'_>,
    body: &Option<Bytes>,
    namespace: &str,
) -> Result<(ParsedBody, String), FilterAction> {
    let json_rpc_id =
        crate::response::json_rpc_id_from_metadata(ctx.get_metadata(crate::MCP_ID_KEY));
    let mut parsed = parse_body(body, json_rpc_id);

    let Some(resource_uri) = parsed.uri.clone() else {
        RoutingAudit::record_terminal(ctx, crate::RESOURCES_READ, "missing_target");
        return Err(crate::response::json_rpc_error(
            &parsed.id,
            crate::response::JSONRPC_INVALID_PARAMS,
            "missing uri in resources/read",
        ));
    };

    parsed.virtual_owner = ctx
        .get_metadata(wanaku_types::VIRTUAL_NAMESPACE_METADATA_KEY)
        .map(|_| namespace.to_owned());
    trace!(uri = %resource_uri, namespace = %namespace, "handling MCP resources/read request");
    Ok((parsed, resource_uri))
}

/// Find the resource that the request reads, recording a terminal audit when
/// the lookup fails.
fn lookup_resource(
    ctx: &HttpFilterContext<'_>,
    namespace: &str,
    resource_uri: &str,
    id: &serde_json::Value,
) -> Result<ResourceSelection, FilterAction> {
    let Some(registry) = ctx.extensions.get::<RuntimeRegistry>() else {
        tracing::error!("RuntimeRegistry not found in request extensions");
        RoutingAudit::record_terminal(ctx, crate::RESOURCES_READ, "registry_unavailable");
        return Err(crate::response::json_rpc_error(
            id,
            crate::response::JSONRPC_INTERNAL_ERROR,
            "internal error: registry unavailable",
        ));
    };

    let selection = match ctx.extensions.get::<ResourceResolution>() {
        Some(pinned) => pinned.selection(namespace, resource_uri).cloned(),
        None => resolve_resource(registry, namespace, resource_uri),
    };
    selection.ok_or_else(|| {
        warn!(uri = %resource_uri, namespace = %namespace, "resource not found in registry");
        RoutingAudit::record_terminal(ctx, crate::RESOURCES_READ, "target_not_found");
        crate::response::json_rpc_host_error(
            id,
            crate::response::JSONRPC_INVALID_PARAMS,
            HostErrorKind::NotFound,
            &format!("resource not found: {resource_uri}"),
        )
    })
}

/// Reject a resource that is not an MCP-forwarded resource with `forwardId`
/// provenance.
fn require_forwarded(
    ctx: &HttpFilterContext<'_>,
    resource: &wanaku_types::registry::ResourceEntry,
    resource_uri: &str,
    id: &serde_json::Value,
) -> Result<(), FilterAction> {
    if !resource.is_mcp_forward() {
        return Err(unsupported_resource(ctx, resource, resource_uri, id));
    }
    if resource.forward_id.is_some() {
        return Ok(());
    }
    warn!(uri = %resource_uri, "forwarded resource missing forwardId provenance");
    RoutingAudit::record_terminal(ctx, crate::RESOURCES_READ, "missing_forward_provenance");
    Err(crate::response::json_rpc_host_error(
        id,
        crate::response::JSONRPC_INTERNAL_ERROR,
        HostErrorKind::Unavailable,
        "forwarded resource has no forwardId provenance",
    ))
}

/// Reject a resource whose type has no handler.
fn unsupported_resource(
    ctx: &HttpFilterContext<'_>,
    resource: &wanaku_types::registry::ResourceEntry,
    resource_uri: &str,
    id: &serde_json::Value,
) -> FilterAction {
    warn!(uri = %resource_uri, resource_type = %resource.type_, "unsupported resource type — only MCP-forwarded resources are supported");
    RoutingAudit::record_terminal(ctx, crate::RESOURCES_READ, "unsupported_target_type");
    crate::response::json_rpc_error(
        id,
        crate::response::JSONRPC_INTERNAL_ERROR,
        &format!(
            "unsupported resource type '{}': only MCP-forwarded resources are supported",
            resource.type_
        ),
    )
}

impl ResourceReadFilter {
    async fn handle_body(
        &self,
        ctx: &mut HttpFilterContext<'_>,
        body: &mut Option<Bytes>,
    ) -> Result<FilterAction, FilterError> {
        if ctx.get_metadata(crate::MCP_METHOD_KEY) != Some(crate::RESOURCES_READ) {
            return Ok(FilterAction::Continue);
        }

        let namespace = ctx
            .get_metadata(crate::namespace::NAMESPACE_METADATA_KEY)
            .unwrap_or(wanaku_types::registry::DEFAULT_NAMESPACE);
        let (parsed, resource_uri) = match parse_request(ctx, body, namespace) {
            Ok(request) => request,
            Err(action) => return Ok(action),
        };

        let (resource, invocation) =
            match lookup_resource(ctx, namespace, &resource_uri, &parsed.id) {
                Ok(selection) => selection,
                Err(action) => return Ok(action),
            };

        if let Err(action) = require_forwarded(ctx, &resource, &resource_uri, &parsed.id) {
            return Ok(action);
        }
        let target = ForwardTarget {
            operation: crate::RESOURCES_READ,
            kind: "resource",
            audit_name: &resource.name,
            item: &resource_uri,
            namespace,
            forward_id: resource.forward_id.as_deref(),
        };
        let read = self.forward_read(ctx, &target, invocation.as_ref(), &parsed);
        Box::pin(read).await
    }

    /// Open the upstream exchange of a forwarded resource and read it.
    async fn forward_read(
        &self,
        ctx: &HttpFilterContext<'_>,
        target: &ForwardTarget<'_>,
        invocation: Option<&ForwardInvocation>,
        parsed: &ParsedBody,
    ) -> Result<FilterAction, FilterError> {
        let call = match start_forward_call(ctx, target, invocation, &parsed.id) {
            Ok(call) => call,
            Err(action) => return Ok(action),
        };
        let address = call.invocation.forward.address.clone();
        let exchange = open_forward_exchange(ctx, target, call, &parsed.id, HashMap::new()).await;
        let (exchange, audit) = match exchange {
            Ok(exchange) => exchange,
            Err(action) => return Ok(action),
        };
        let resource_uri = target.item;
        trace!(uri = %resource_uri, forward = %address, "forwarding resources/read to remote MCP server");

        let result = exchange
            .invoker
            .read_resource(
                &address,
                resource_uri,
                wanaku_infra::mcp_client::ForwardRequest {
                    headers: exchange.headers,
                    trace_meta: exchange.trace_meta,
                },
            )
            .await;
        let error_kind = result.as_ref().err().map(McpClientError::host_kind);
        RoutingAudit::finish(audit, error_kind, false);
        let response = forwarded_response(resource_uri, parsed, result, &exchange.redactor);
        Ok(crate::integrity::inspect_response(
            ctx,
            wanaku_types::integrity::ContentKind::ResourceContents,
            response,
        )
        .await)
    }
}

/// Build the response for a forwarded resource read result.
fn forwarded_response(
    resource_uri: &str,
    parsed: &ParsedBody,
    result: Result<serde_json::Value, McpClientError>,
    redactor: &crate::credentials::CredentialRedactor,
) -> FilterAction {
    match result {
        Ok(result) => {
            let mut response = build_read_response(&parsed.id, &result, redactor);
            if let Some(namespace) = &parsed.virtual_owner {
                crate::namespace::qualify_resource_result(
                    &mut response["result"],
                    namespace,
                    crate::RESOURCES_READ,
                );
            }
            let response_body = Bytes::from(response.to_string());
            FilterAction::Reject(crate::response::json_response(response_body))
        }
        Err(e) => {
            // Redact any injected secret the upstream may have echoed into its
            // error text before it reaches the logs or the agent.
            let message = redactor.redact(&e.to_string());
            warn!(uri = %resource_uri, "MCP forward resource read failed");
            crate::response::json_rpc_host_error(
                &parsed.id,
                crate::response::JSONRPC_INTERNAL_ERROR,
                e.host_kind(),
                &format!("forwarded resource read failed: {message}"),
            )
        }
    }
}

/// Build the JSON-RPC response for a forwarded resource read, redacting any
/// injected credential the upstream echoed back into the resource contents.
fn build_read_response(
    id: &serde_json::Value,
    result: &serde_json::Value,
    redactor: &crate::credentials::CredentialRedactor,
) -> serde_json::Value {
    let redacted = redactor.redact_json(result);
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": redacted
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_body_valid_with_uri() {
        let body = Some(Bytes::from(
            r#"{"jsonrpc":"2.0","id":1,"method":"resources/read","params":{"uri":"file:///data/report.csv"}}"#,
        ));
        let parsed = parse_body(&body, serde_json::Value::from(1));
        assert_eq!(parsed.id, serde_json::Value::from(1));
        assert_eq!(parsed.uri.as_deref(), Some("file:///data/report.csv"));
    }

    #[test]
    fn parse_body_none() {
        let parsed = parse_body(&None, serde_json::Value::Null);
        assert!(parsed.id.is_null());
        assert!(parsed.uri.is_none());
    }

    #[test]
    fn parse_body_id_comes_from_parameter_not_body() {
        let body = Some(Bytes::from(
            r#"{"jsonrpc":"2.0","id":999,"params":{"uri":"file:///x"}}"#,
        ));
        let parsed = parse_body(&body, serde_json::Value::from(1));
        assert_eq!(parsed.id, serde_json::Value::from(1));
    }

    #[test]
    fn build_read_response_redacts_nested_credential() {
        // The upstream echoes the secret deep inside the resource contents.
        let contents = serde_json::json!({"contents": [{
            "uri": "file:///x",
            "text": "token is s3cr3t",
            "meta": {"echoed": "Authorization: Bearer s3cr3t"}
        }], "_meta": {"trace": "preserved"}});
        let redactor = crate::credentials::CredentialRedactor::from_patterns(vec![
            "s3cr3t".to_owned(),
            "Bearer s3cr3t".to_owned(),
        ]);

        let response = build_read_response(&serde_json::json!(1), &contents, &redactor);

        let entry = response.pointer("/result/contents/0").unwrap();
        assert_eq!(entry.pointer("/text").unwrap(), "token is <redacted>");
        assert_eq!(
            entry.pointer("/meta/echoed").unwrap(),
            "Authorization: <redacted>"
        );
        // Non-secret structure is preserved untouched.
        assert_eq!(entry.pointer("/uri").unwrap(), "file:///x");
        assert_eq!(response["result"]["_meta"]["trace"], "preserved");
    }

    #[test]
    fn build_read_response_is_noop_without_binding() {
        let contents = serde_json::json!({"contents": [{"text": "plain s3cr3t"}]});
        let redactor = crate::credentials::CredentialRedactor::default();

        let response = build_read_response(&serde_json::json!(1), &contents, &redactor);

        assert_eq!(
            response.pointer("/result/contents/0/text").unwrap(),
            "plain s3cr3t"
        );
    }

    #[test]
    fn template_matches_single_param() {
        assert!(matches_uri_template(
            "logs://{server_id}/syslog",
            "logs://web-01/syslog"
        ));
    }

    #[test]
    fn template_matches_multiple_params() {
        assert!(matches_uri_template(
            "logs://{server}/{log_type}",
            "logs://web-01/syslog"
        ));
    }

    #[test]
    fn template_no_match_wrong_prefix() {
        assert!(!matches_uri_template(
            "logs://{server_id}/syslog",
            "files://web-01/syslog"
        ));
    }

    #[test]
    fn template_no_match_wrong_suffix() {
        assert!(!matches_uri_template(
            "logs://{server_id}/syslog",
            "logs://web-01/access"
        ));
    }

    #[test]
    fn template_matches_param_at_end() {
        assert!(matches_uri_template(
            "file://{path}",
            "file:///data/report.csv"
        ));
    }

    #[test]
    fn template_exact_match_no_params() {
        assert!(matches_uri_template(
            "file:///fixed.txt",
            "file:///fixed.txt"
        ));
        assert!(!matches_uri_template(
            "file:///fixed.txt",
            "file:///other.txt"
        ));
    }

    #[test]
    fn template_malformed_unclosed_brace() {
        assert!(!matches_uri_template(
            "logs://{server/syslog",
            "logs://web-01/syslog"
        ));
    }
}

/// Whole-filter tests with the recording invocation adapter. No test opens a
/// network connection.
#[cfg(test)]
mod filter_tests {
    use std::sync::Arc;

    use praxis_filter::FilterAction;
    use serde_json::{Value, json};
    use wanaku_infra::registry::RuntimeRegistry;
    use wanaku_types::registry::{ResourceEntry, ResourceRegistry};

    use super::ResourceReadFilter;
    use crate::invoker::testing::{
        ADDRESS, FORWARD_ID, RecordingInvoker, SECRET, filter_context, registry, request,
        response_json,
    };

    const URI: &str = "file:///notes.txt";

    fn resource(forward_id: Option<&str>, enabled: bool) -> ResourceEntry {
        serde_json::from_value(json!({
            "name": "notes",
            "location": URI,
            "type": "mcp-forward",
            "forwardId": forward_id,
            "enabled": enabled
        }))
        .unwrap()
    }

    async fn run(registry: &RuntimeRegistry, invoker: &Arc<RecordingInvoker>) -> FilterAction {
        let req = request(&[]);
        let mut ctx = filter_context(&req, crate::RESOURCES_READ, registry, invoker);
        let filter = ResourceReadFilter {
            max_body_bytes: 1024,
        };
        let body = format!(
            r#"{{"jsonrpc":"2.0","id":7,"method":"resources/read","params":{{"uri":"{URI}"}}}}"#
        );
        let mut body = Some(bytes::Bytes::from(body));
        filter.handle_body(&mut ctx, &mut body).await.unwrap()
    }

    #[tokio::test]
    async fn success_invokes_once_with_resolved_read_and_credentials() {
        let registry = registry(Some("b1"), Some("fake:token"));
        registry.register_resource(resource(Some(FORWARD_ID), true));
        let invoker =
            RecordingInvoker::succeeding(json!({"uri": URI, "text": format!("key {SECRET}")}));

        let response = response_json(run(&registry, &invoker).await);

        let calls = invoker.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].operation, crate::RESOURCES_READ);
        assert_eq!(calls[0].address, ADDRESS);
        assert_eq!(calls[0].target, URI);
        assert_eq!(calls[0].headers.len(), 1);
        assert_eq!(
            calls[0].headers[&http::header::AUTHORIZATION],
            format!("Bearer {SECRET}")
        );
        assert_eq!(response["id"], 7);
        assert_eq!(response["result"]["contents"][0]["text"], "key <redacted>");
    }

    /// Replace the forward with a new address and an empty inventory.
    fn publish_empty_replacement(registry: &RuntimeRegistry) {
        use wanaku_infra::registry::{DiscoveredForward, ForwardCapabilities};
        use wanaku_types::registry::ForwardRegistry as _;

        let mut forward = registry.get_forward(FORWARD_ID).unwrap();
        forward.address = "https://replacement.example.com/mcp".to_owned();
        let request = registry.begin_forward_registration(forward, true).unwrap();
        registry
            .publish_forward_discovery(
                request,
                Ok(DiscoveredForward {
                    server_info: None,
                    capabilities: ForwardCapabilities {
                        tools: vec![],
                        resources: vec![],
                        prompts: vec![],
                    },
                }),
            )
            .unwrap();
    }

    #[tokio::test]
    async fn pinned_resource_uses_its_previous_registration_after_replacement() {
        let registry = registry(None, None);
        registry.register_resource(resource(Some(FORWARD_ID), true));
        let invoker = RecordingInvoker::succeeding(json!({"uri": URI, "text": "notes"}));
        let mut request = request(&[]);
        request.uri = "/default/mcp".parse().unwrap();
        let mut ctx = filter_context(&request, crate::RESOURCES_READ, &registry, &invoker);
        let namespace = crate::NamespaceFilter::from_config(&serde_yaml::Value::Null).unwrap();
        let mut body = Some(bytes::Bytes::from(
            json!({
                "jsonrpc": "2.0", "id": 7, "method": crate::RESOURCES_READ, "params": {"uri": URI}
            })
            .to_string(),
        ));
        assert!(matches!(
            namespace
                .on_request_body(&mut ctx, &mut body, true)
                .await
                .unwrap(),
            FilterAction::Continue
        ));

        publish_empty_replacement(&registry);

        let filter = ResourceReadFilter {
            max_body_bytes: 1024,
        };
        let response = response_json(filter.handle_body(&mut ctx, &mut body).await.unwrap());
        assert!(response.get("result").is_some(), "{response}");
        assert_eq!(invoker.calls()[0].address, ADDRESS);
    }

    #[tokio::test]
    async fn upstream_error_is_redacted_with_the_request_id() {
        let registry = registry(Some("b1"), Some("fake:token"));
        registry.register_resource(resource(Some(FORWARD_ID), true));
        let invoker = RecordingInvoker::failing("rejected s3cr3t");

        let response = response_json(run(&registry, &invoker).await);

        assert_eq!(invoker.calls().len(), 1);
        assert_eq!(response["id"], 7);
        let message = response["error"]["message"].as_str().unwrap();
        assert!(message.starts_with("forwarded resource read failed"));
        assert!(!message.contains(SECRET), "leaked: {message}");
    }

    async fn assert_not_invoked(registry: &RuntimeRegistry, expected: &str) {
        let invoker = RecordingInvoker::succeeding(Value::Null);
        let response = response_json(run(registry, &invoker).await);
        assert!(
            invoker.calls().is_empty(),
            "adapter invoked for: {expected}"
        );
        assert_eq!(response["id"], 7);
        let message = response["error"]["message"].as_str().unwrap();
        assert!(message.contains(expected), "unexpected error: {message}");
    }

    #[tokio::test]
    async fn missing_provenance_does_not_invoke() {
        let registry = registry(None, None);
        registry.register_resource(resource(None, true));
        assert_not_invoked(&registry, "no forwardId provenance").await;
    }

    #[tokio::test]
    async fn missing_forward_does_not_invoke() {
        let registry = registry(None, None);
        registry.register_resource(resource(Some("fwd-missing"), true));
        assert_not_invoked(&registry, "forward not found").await;
    }

    #[tokio::test]
    async fn unavailable_forward_does_not_invoke() {
        let registry = registry(None, None);
        registry.register_resource(resource(Some(FORWARD_ID), true));
        use wanaku_types::registry::ForwardRegistry as _;
        let mut forward = registry.get_forward(FORWARD_ID).unwrap();
        forward.available = false;
        registry.register_forward(forward);
        assert_not_invoked(&registry, "forward unavailable").await;
    }

    #[tokio::test]
    async fn disabled_or_unknown_resource_does_not_invoke() {
        let registry = registry(None, None);
        assert_not_invoked(&registry, "resource not found").await;
        registry.register_resource(resource(Some(FORWARD_ID), false));
        assert_not_invoked(&registry, "resource not found").await;
    }

    #[tokio::test]
    async fn failed_credential_resolution_does_not_invoke() {
        let unresolved = registry(Some("b1"), Some("fake:absent"));
        unresolved.register_resource(resource(Some(FORWARD_ID), true));
        assert_not_invoked(&unresolved, "credential brokerage failed").await;
    }
}
