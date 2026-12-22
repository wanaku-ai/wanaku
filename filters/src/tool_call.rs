use std::collections::HashMap;

use bytes::Bytes;
use http::{HeaderName, HeaderValue};
use praxis_filter::{FilterAction, FilterError, HttpFilterContext};
use tracing::{trace, warn};
use wanaku_infra::mcp_client::{CallToolResponse, McpClientError, McpInvoker, ToolInvocation};
use wanaku_infra::registry::{ForwardAdmission, ForwardInvocation, RuntimeRegistry};
use wanaku_infra::trace::{RequestTrace, Span};
use wanaku_types::config::ENV;
use wanaku_types::registry::ToolEntry;
use wanaku_types::trace::{SpanCategory, SpanStatus};
use wanaku_types::wasm::HostErrorKind;

use crate::credentials::{ForwardCall, ForwardTarget, open_forward_exchange, start_forward_call};
use crate::routing_audit::RoutingAudit;

crate::body_filter_boilerplate!(ToolCallFilter, "wanaku_tool_call");

struct ParsedBody {
    id: serde_json::Value,
    arguments: HashMap<String, serde_json::Value>,
    virtual_owner: Option<String>,
}

fn parse_body(body: &Option<Bytes>, json_rpc_id: serde_json::Value) -> ParsedBody {
    let arguments = crate::json_rpc::JsonRpcParams::parse(body)
        .arguments
        .into_iter()
        .collect();
    ParsedBody {
        id: json_rpc_id,
        arguments,
        virtual_owner: None,
    }
}

/// Return the tool that namespace resolution pinned, or look it up in the
/// registry when no resolution stage ran.
fn select_tool(
    ctx: &HttpFilterContext<'_>,
    registry: &RuntimeRegistry,
    namespace: &str,
    tool_name: &str,
) -> Option<(ToolEntry, Option<ForwardInvocation>)> {
    match ctx.extensions.get::<wanaku_types::wasm::ResolvedTool>() {
        Some(selected)
            if selected.0.name == tool_name
                && selected
                    .0
                    .namespace
                    .as_deref()
                    .unwrap_or(wanaku_types::registry::DEFAULT_NAMESPACE)
                    == namespace =>
        {
            Some((
                selected.0.clone(),
                ctx.extensions.get::<ForwardInvocation>().cloned(),
            ))
        }
        // Legacy standalone filters have no namespace-resolution stage.
        // Once that stage ran, absence and identity must stay fixed.
        None if ctx
            .extensions
            .get::<wanaku_types::wasm::ToolResolutionComplete>()
            .is_none() =>
        {
            registry.resolve_tool(namespace, tool_name)
        }
        _ => None,
    }
}

fn resolve_tool(
    ctx: &HttpFilterContext<'_>,
    registry: &RuntimeRegistry,
    namespace: &str,
    tool_name: &str,
    id: &serde_json::Value,
) -> Result<(ToolEntry, Option<ForwardInvocation>), FilterAction> {
    match select_tool(ctx, registry, namespace, tool_name) {
        Some((t, forward)) => {
            tracing::debug!(
                tool = %t.name,
                uri = %t.uri,
                type_ = %t.type_,
                "resolved tool from registry"
            );
            Ok((t, forward))
        }
        None => {
            warn!(tool = %tool_name, "tool not found in registry");
            Err(crate::response::json_rpc_host_error(
                id,
                crate::response::JSONRPC_INVALID_PARAMS,
                HostErrorKind::NotFound,
                &format!("tool not found: {tool_name}"),
            ))
        }
    }
}

fn arguments_are_object(body: &Option<Bytes>) -> bool {
    !body
        .as_ref()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(bytes).ok())
        .and_then(|request| {
            request
                .get("params")
                .and_then(|params| params.get("arguments"))
                .cloned()
        })
        .is_some_and(|arguments| !arguments.is_object())
}

/// Validate the `tools/call` body and read the tool name from the request metadata.
fn parse_request(
    ctx: &HttpFilterContext<'_>,
    body: &Option<Bytes>,
) -> Result<(ParsedBody, String), FilterAction> {
    let json_rpc_id =
        crate::response::json_rpc_id_from_metadata(ctx.get_metadata(crate::MCP_ID_KEY));
    if !arguments_are_object(body) {
        RoutingAudit::record_terminal(ctx, crate::TOOLS_CALL, "invalid_arguments");
        return Err(crate::response::json_rpc_error(
            &json_rpc_id,
            crate::response::JSONRPC_INVALID_PARAMS,
            "tool arguments must be an object",
        ));
    }
    let parsed = parse_body(body, json_rpc_id);
    match ctx.get_metadata(crate::MCP_NAME_KEY) {
        Some(n) => Ok((parsed, n.to_owned())),
        None => {
            RoutingAudit::record_terminal(ctx, crate::TOOLS_CALL, "missing_target");
            Err(crate::response::json_rpc_error(
                &parsed.id,
                crate::response::JSONRPC_INVALID_PARAMS,
                "missing tool name in tools/call",
            ))
        }
    }
}

/// Return the namespace the request targets.
fn request_namespace<'a>(ctx: &'a HttpFilterContext<'_>) -> &'a str {
    ctx.get_metadata(crate::namespace::NAMESPACE_METADATA_KEY)
        .unwrap_or(wanaku_types::registry::DEFAULT_NAMESPACE)
}

/// Record the virtual namespace owner, strip the correlation argument and log
/// the call. Returns the conversation id.
fn prepare_call(ctx: &HttpFilterContext<'_>, parsed: &mut ParsedBody, tool_name: &str) -> String {
    let namespace = request_namespace(ctx);
    parsed.virtual_owner = ctx
        .get_metadata(wanaku_types::VIRTUAL_NAMESPACE_METADATA_KEY)
        .map(|_| namespace.to_owned());
    let conversation_id = take_conversation_id(&mut parsed.arguments);
    log_tool_call(ctx, tool_name, namespace, &conversation_id, parsed);
    conversation_id
}

/// Remove the correlation argument from the tool arguments and return its value.
fn take_conversation_id(arguments: &mut HashMap<String, serde_json::Value>) -> String {
    arguments
        .remove(wanaku_types::correlation::REQUEST_ID_ARG)
        .map_or_else(
            || "-".to_owned(),
            |v| match v {
                serde_json::Value::String(s) => s,
                other => other.to_string(),
            },
        )
}

/// Log the `tools/call` request without header or argument values.
fn log_tool_call(
    ctx: &HttpFilterContext<'_>,
    tool_name: &str,
    namespace: &str,
    conversation_id: &str,
    parsed: &ParsedBody,
) {
    let request_id = ctx
        .request
        .headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("-");

    // Never trace header values: forwarded requests can carry credentials
    // (e.g. Authorization) and broker-managed credential headers. Only the
    // header names are safe to log. See issue #1874 (redaction boundary).
    for name in ctx.request.headers.keys() {
        tracing::trace!(header = %name, "tools/call request header present");
    }

    tracing::info!(
        tool = %tool_name,
        namespace = %namespace,
        conversation_id = %conversation_id,
        x_request_id = %request_id,
        "tools/call"
    );

    // #1964: never log argument values — a tools/call argument can carry an
    // injected credential or PII. Log only the argument key names so the
    // request shape stays debuggable without exposing secrets.
    tracing::debug!(
        tool = %tool_name,
        argument_keys = ?parsed.arguments.keys().collect::<Vec<_>>(),
        "parsed tools/call request body (x-request-id stripped, argument values not logged)"
    );
}

/// Find the tool in the registry, recording a terminal audit when the lookup fails.
fn lookup_tool(
    ctx: &HttpFilterContext<'_>,
    tool_name: &str,
    id: &serde_json::Value,
) -> Result<(ToolEntry, Option<ForwardInvocation>), FilterAction> {
    let namespace = request_namespace(ctx);
    let Some(registry) = ctx.extensions.get::<RuntimeRegistry>() else {
        tracing::error!("RuntimeRegistry not found in request extensions");
        RoutingAudit::record_terminal(ctx, crate::TOOLS_CALL, "registry_unavailable");
        return Err(crate::response::json_rpc_error(
            id,
            crate::response::JSONRPC_INTERNAL_ERROR,
            "internal error: registry unavailable",
        ));
    };

    resolve_tool(ctx, registry, namespace, tool_name, id).inspect_err(|_| {
        RoutingAudit::record_terminal(ctx, crate::TOOLS_CALL, "target_not_found");
    })
}

/// Run a WASM tool handler and inspect its result.
async fn call_wasm_tool(
    ctx: &mut HttpFilterContext<'_>,
    parsed: &ParsedBody,
    tool: &ToolEntry,
) -> Result<FilterAction, FilterError> {
    let response = crate::wasm::call_handler(ctx, &parsed.id, tool, &parsed.arguments).await?;
    Ok(crate::integrity::inspect_response(
        ctx,
        wanaku_types::integrity::ContentKind::ToolResult,
        response,
    )
    .await)
}

/// Reject a tool whose type has no handler.
fn unsupported_tool(
    ctx: &HttpFilterContext<'_>,
    parsed: &ParsedBody,
    tool: &ToolEntry,
) -> FilterAction {
    warn!(tool = %tool.name, tool_type = %tool.type_, "unsupported tool type — only MCP-forwarded tools are supported");
    RoutingAudit::record_terminal(ctx, crate::TOOLS_CALL, "unsupported_target_type");
    crate::response::json_rpc_error(
        &parsed.id,
        crate::response::JSONRPC_INTERNAL_ERROR,
        &format!(
            "unsupported tool type '{}': only MCP-forwarded tools are supported",
            tool.type_
        ),
    )
}

/// The governed item of a forwarded `tools/call`.
fn forward_target(tool: &ToolEntry) -> ForwardTarget<'_> {
    ForwardTarget {
        operation: crate::TOOLS_CALL,
        kind: "tool",
        audit_name: &tool.name,
        item: &tool.name,
        namespace: tool
            .namespace
            .as_deref()
            .unwrap_or(wanaku_types::registry::DEFAULT_NAMESPACE),
        forward_id: tool.forward_id.as_deref(),
    }
}

/// Check the forward provenance of a forwarded tool, then start the call.
fn start_forward<'a>(
    ctx: &HttpFilterContext<'_>,
    tool: &ToolEntry,
    invocation: Option<&'a ForwardInvocation>,
    id: &serde_json::Value,
) -> Result<ForwardCall<'a>, FilterAction> {
    if tool.forward_id.is_none() {
        warn!(tool = %tool.name, "forwarded tool missing forwardId provenance");
        RoutingAudit::record_terminal(ctx, crate::TOOLS_CALL, "missing_forward_provenance");
        return Err(crate::response::json_rpc_error(
            id,
            crate::response::JSONRPC_INTERNAL_ERROR,
            "forwarded tool has no forwardId provenance",
        ));
    }
    start_forward_call(ctx, &forward_target(tool), invocation, id)
}

/// Map allow-listed client headers into the tool arguments, then validate the
/// arguments against the tool schema. Returns the call for the next step, or
/// the response that ends the call.
async fn prepare_arguments<'a>(
    ctx: &HttpFilterContext<'_>,
    parsed: &mut ParsedBody,
    tool: &ToolEntry,
    forward_headers: &HashMap<HeaderName, HeaderValue>,
    call: ForwardCall<'a>,
) -> Result<ForwardCall<'a>, FilterAction> {
    if tool.inject_header_args() {
        let previous_len = parsed.arguments.len();
        inject_header_arguments(&mut parsed.arguments, &tool.input_schema, forward_headers);
        if parsed.arguments.len() > previous_len {
            crate::integrity::inspect_mapped_arguments(ctx, &mut parsed.arguments, &parsed.id)
                .await?;
        }
    }

    if let Err(message) = crate::wasm::validate_traced(ctx, tool, &parsed.arguments) {
        let action = crate::response::json_rpc_error(
            &parsed.id,
            crate::response::JSONRPC_INVALID_PARAMS,
            &message,
        );
        return Err(RoutingAudit::reject(
            call.audit,
            action,
            "invalid_arguments",
        ));
    }
    Ok(call)
}

impl ToolCallFilter {
    async fn handle_body(
        &self,
        ctx: &mut HttpFilterContext<'_>,
        body: &mut Option<Bytes>,
    ) -> Result<FilterAction, FilterError> {
        if ctx.get_metadata(crate::MCP_METHOD_KEY) != Some(crate::TOOLS_CALL) {
            return Ok(FilterAction::Continue);
        }

        let (mut parsed, tool_name) = match parse_request(ctx, body) {
            Ok(request) => request,
            Err(action) => return Ok(action),
        };
        let conversation_id = prepare_call(ctx, &mut parsed, &tool_name);

        let (tool, admission) = match lookup_tool(ctx, &tool_name, &parsed.id) {
            Ok(tool) => tool,
            Err(action) => return Ok(action),
        };

        if tool.type_ == "wasm" {
            return call_wasm_tool(ctx, &parsed, &tool).await;
        }

        if tool.is_mcp_forward() {
            let target = (&tool, admission.as_ref());
            let call = Self::forward_tool(ctx, &mut parsed, target, &conversation_id);
            return Box::pin(call).await;
        }

        Ok(unsupported_tool(ctx, &parsed, &tool))
    }

    async fn forward_tool(
        ctx: &mut HttpFilterContext<'_>,
        parsed: &mut ParsedBody,
        (tool, invocation): (&ToolEntry, Option<&ForwardInvocation>),
        conversation_id: &str,
    ) -> Result<FilterAction, FilterError> {
        let call = match start_forward(ctx, tool, invocation, &parsed.id) {
            Ok(call) => call,
            Err(action) => return Ok(action),
        };
        let invocation = call.invocation;

        let forward_headers = collect_forward_headers(&ctx.request.headers, tool);
        let call = match prepare_arguments(ctx, parsed, tool, &forward_headers, call).await {
            Ok(call) => call,
            Err(action) => return Ok(action),
        };

        // Inject brokered credentials only after governance has allowed the
        // call and after client-header argument mapping, so managed
        // credentials never leak into tool arguments.
        let target = forward_target(tool);
        let exchange = open_forward_exchange(ctx, &target, call, &parsed.id, forward_headers);
        let (exchange, audit) = match Box::pin(exchange).await {
            Ok(exchange) => exchange,
            Err(action) => return Ok(action),
        };

        tracing::debug!(
            "Invoking tool {} with a tracking id of {conversation_id}",
            tool.name
        );
        let target = (invocation.forward.address.as_str(), &invocation.admission);
        let span = RequestTrace::child(ctx, SpanCategory::ForwardedTool)
            .map(|span| span.with_component(&tool.name));
        let response =
            Self::handle_forwarded_call(target, &tool.name, parsed, (exchange, audit), span)
                .await?;
        let kind = wanaku_types::integrity::ContentKind::ToolResult;
        Ok(crate::integrity::inspect_response(ctx, kind, response).await)
    }

    async fn handle_forwarded_call(
        (address, admission): (&str, &ForwardAdmission),
        tool_name: &str,
        parsed: &ParsedBody,
        (exchange, audit): (crate::credentials::ForwardExchange, Option<RoutingAudit>),
        span: Option<Span>,
    ) -> Result<FilterAction, FilterError> {
        let forward_headers = exchange.headers;
        trace!(
            tool = %tool_name,
            uri = %address,
            forwarded_header_count = forward_headers.len(),
            "forwarding tools/call to remote MCP server"
        );

        let arguments = serde_json::Value::Object(parsed.arguments.clone().into_iter().collect());

        // #1964: capture the exact forwarded header values before they move into
        // the MCP client. These are allow-listed request headers (for example,
        // injected auth credentials). If the upstream echoes one in an error, the
        // error path redacts it by exact match, even when it has no known shape.
        let forwarded_values = forwarded_header_values(&forward_headers);

        let invocation = ToolInvocation {
            address,
            tool_name,
            arguments,
            headers: forward_headers,
            trace_meta: exchange.trace_meta,
            admission,
        };
        let result = traced_call(exchange.invoker.as_ref(), invocation, span).await;
        finish_call_audit(audit, &result);
        Ok(forwarded_response(
            tool_name,
            parsed,
            result,
            &exchange.redactor,
            &forwarded_values,
        ))
    }
}

/// Record the outcome of a forwarded call in its routing audit.
/// Call the tool inside its trace span and record the span status.
async fn traced_call(
    invoker: &dyn McpInvoker,
    mut invocation: ToolInvocation<'_>,
    span: Option<Span>,
) -> Result<CallToolResponse, McpClientError> {
    if let Some(span) = &span {
        invocation.trace_meta = span.propagation(std::mem::take(&mut invocation.trace_meta));
    }
    let result = Span::instrument(span.as_ref(), invoker.call_tool(invocation)).await;
    if let Some(span) = span {
        span.finish(match &result {
            Ok(result) if !result.is_error => SpanStatus::Ok,
            Err(McpClientError::Timeout { .. }) => SpanStatus::Timeout,
            _ => SpanStatus::Error,
        });
    }
    result
}

fn finish_call_audit(
    audit: Option<RoutingAudit>,
    result: &Result<CallToolResponse, McpClientError>,
) {
    RoutingAudit::finish(
        audit,
        result.as_ref().err().map(McpClientError::host_kind),
        result.as_ref().is_ok_and(|result| result.is_error),
    );
}

/// Build the response for a forwarded call result.
fn forwarded_response(
    tool_name: &str,
    parsed: &ParsedBody,
    result: Result<
        wanaku_infra::mcp_client::CallToolResponse,
        wanaku_infra::mcp_client::McpClientError,
    >,
    redactor: &crate::credentials::CredentialRedactor,
    forwarded_values: &[String],
) -> FilterAction {
    match result {
        Ok(call_result) => forwarded_success(parsed, &call_result, redactor, forwarded_values),
        Err(e) => {
            warn!(tool = %tool_name, "MCP forward call failed");
            forwarded_failure(parsed, &e, redactor, forwarded_values)
        }
    }
}

/// Build the response for a successful forwarded call, qualified for a
/// virtual namespace owner.
fn forwarded_success(
    parsed: &ParsedBody,
    call_result: &CallToolResponse,
    redactor: &crate::credentials::CredentialRedactor,
    forwarded_values: &[String],
) -> FilterAction {
    let mut response = build_success_response(&parsed.id, call_result, redactor, forwarded_values);
    if let Some(namespace) = &parsed.virtual_owner {
        crate::namespace::qualify_resource_result(
            &mut response["result"],
            namespace,
            crate::TOOLS_CALL,
        );
    }
    let response_body = Bytes::from(response.to_string());
    FilterAction::Reject(crate::response::json_response(response_body))
}

/// Build the error response for a failed forwarded call, with forwarded values
/// and brokered secrets redacted from the upstream error.
fn forwarded_failure(
    parsed: &ParsedBody,
    error: &McpClientError,
    redactor: &crate::credentials::CredentialRedactor,
    forwarded_values: &[String],
) -> FilterAction {
    // #1964: redact forwarded header values, their token segments, and
    // audit-shaped text from the upstream error.
    let detail = redacted_forward_error(error, forwarded_values);
    // #1874: also strip any brokered secret the upstream echoed back,
    // matched by the exact injected material as a backstop.
    let detail = redactor.redact(&detail);
    crate::response::json_rpc_host_error(
        &parsed.id,
        crate::response::JSONRPC_INTERNAL_ERROR,
        error.host_kind(),
        &detail,
    )
}

/// Collect the readable forwarded header values so the error path can redact them.
///
/// #1964: a non-UTF-8 or empty value cannot appear as readable text in an error
/// string, so this skips those values.
fn forwarded_header_values(forward_headers: &HashMap<HeaderName, HeaderValue>) -> Vec<String> {
    forward_headers
        .values()
        .filter_map(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Build the exact strings to remove from a failed forwarded-call error.
///
/// #1964: an upstream error can echo a forwarded credential verbatim, or it can
/// echo only the token part after the auth scheme (for example, `Bearer ` is
/// stripped). This returns each full value and each whitespace-separated segment,
/// sorted from longest to shortest. Every segment comes from a value that Wanaku
/// forwarded, so it is safe to redact all of them, including a short segment. The
/// only over-redaction is an auth-scheme keyword such as `Bearer`, which is
/// acceptable diagnostic noise. The longest-first order stops a short value from
/// mangling a longer value that contains it.
fn redaction_needles(forwarded_values: &[String]) -> Vec<String> {
    let mut needles: Vec<String> = Vec::new();
    for value in forwarded_values {
        needles.push(value.clone());
        for segment in value.split_whitespace() {
            needles.push(segment.to_owned());
        }
    }
    needles.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    needles.dedup();
    needles
}

/// Build the client-facing and log-facing detail for a failed forwarded call.
///
/// #1964: the upstream error string can echo injected credentials (forwarded
/// auth headers, `x-mcp-header` arguments). First remove the forwarded header
/// values and their token segments, so an opaque credential is redacted
/// regardless of shape. Then apply the shared redactor as a backstop for any
/// other credential-shaped text. A credential-shaped detail collapses to
/// `[REDACTED]` in full; an ordinary error passes through unchanged.
fn redacted_forward_error(error: &impl std::fmt::Display, forwarded_values: &[String]) -> String {
    redact_forwarded_text(
        &format!("forwarded tool call failed: {error}"),
        forwarded_values,
    )
}

/// Apply the #1964 forwarded-value and shape-based redaction to arbitrary text.
///
/// #1964: remove each forwarded header value and its token segments, then apply
/// the shared `AuditRedactor` to collapse any remaining credential-shaped text.
/// Shared by the transport-error path and the tool-error content path so both
/// sanitize an echoed credential the same way.
fn redact_forwarded_text(text: &str, forwarded_values: &[String]) -> String {
    let mut detail = text.to_owned();
    for needle in redaction_needles(forwarded_values) {
        if detail.contains(needle.as_str()) {
            detail = detail.replace(needle.as_str(), "[REDACTED]");
        }
    }
    wanaku_types::audit_redaction::AuditRedactor::default().redact_string(&mut detail);
    detail
}

/// Build the JSON-RPC success payload for a forwarded tool call, redacting any
/// injected credential the upstream echoed back into its content.
///
/// #1874: always strip brokered secrets from the content. #1964: when the
/// upstream reports a tool-level failure (`isError`), also strip forwarded header
/// values and credential-shaped text, so a tool error that echoes a credential is
/// sanitized the same way a transport error is.
fn build_success_response(
    id: &serde_json::Value,
    call_result: &CallToolResponse,
    redactor: &crate::credentials::CredentialRedactor,
    forwarded_values: &[String],
) -> serde_json::Value {
    let mut result = redactor.redact_json(&call_result.result);
    if call_result.is_error {
        redact_tool_error(&mut result, forwarded_values);
    }
    // Retain the existing explicit false value for older upstreams that omit it.
    result["isError"] = serde_json::Value::Bool(call_result.is_error);

    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

/// Apply the existing tool-error redaction to all supported result payloads.
fn redact_tool_error(value: &mut serde_json::Value, forwarded_values: &[String]) {
    match value {
        serde_json::Value::String(text) => {
            *text = redact_forwarded_text(text, forwarded_values);
        }
        serde_json::Value::Array(items) => {
            for item in items {
                redact_tool_error(item, forwarded_values);
            }
        }
        serde_json::Value::Object(fields) => {
            for (key, mut item) in std::mem::take(fields) {
                redact_tool_error(&mut item, forwarded_values);
                fields.insert(redact_forwarded_text(&key, forwarded_values), item);
            }
        }
        serde_json::Value::Number(number) => {
            let text = number.to_string();
            let redacted = redact_forwarded_text(&text, forwarded_values);
            if text != redacted {
                *value = serde_json::Value::String(redacted);
            }
        }
        _ => {}
    }
}

fn inject_header_arguments(
    arguments: &mut HashMap<String, serde_json::Value>,
    input_schema: &serde_json::Value,
    forward_headers: &HashMap<HeaderName, HeaderValue>,
) {
    if forward_headers.is_empty() {
        return;
    }

    let Some(properties) = input_schema.get("properties").and_then(|p| p.as_object()) else {
        return;
    };

    for (prop_name, prop_schema) in properties {
        let Some(header_name) = prop_schema.get("x-mcp-header").and_then(|h| h.as_str()) else {
            continue;
        };

        if arguments.contains_key(prop_name) {
            continue;
        }

        let header_key = HeaderName::from_bytes(header_name.as_bytes()).ok();
        let value = header_key.and_then(|k| forward_headers.get(&k));

        if let Some(val) = value.and_then(|v| v.to_str().ok()) {
            trace!(
                property = %prop_name,
                header = %header_name,
                "injecting forwarded header as tool argument (x-mcp-header)"
            );
            arguments.insert(prop_name.clone(), serde_json::Value::String(val.to_owned()));
        }
    }
}

fn collect_forward_headers(
    request_headers: &http::HeaderMap,
    tool: &ToolEntry,
) -> HashMap<HeaderName, HeaderValue> {
    let global = &ENV.forward_headers;
    let per_tool = tool.forward_headers();
    extract_allowed_headers(request_headers, global, &per_tool)
}

const DENIED_HEADERS: &[&str] = &[
    "accept",
    "mcp-session-id",
    "last-event-id",
    "host",
    "content-type",
    "content-length",
    "transfer-encoding",
    "connection",
];

fn extract_allowed_headers(
    request_headers: &http::HeaderMap,
    global_allowlist: &[String],
    tool_allowlist: &[String],
) -> HashMap<HeaderName, HeaderValue> {
    if global_allowlist.is_empty() && tool_allowlist.is_empty() {
        return HashMap::new();
    }

    let mut result = HashMap::new();

    for (name, value) in request_headers {
        let name_lower = name.as_str().to_lowercase();

        if DENIED_HEADERS.contains(&name_lower.as_str()) {
            if global_allowlist.contains(&name_lower) || tool_allowlist.contains(&name_lower) {
                warn!(header = %name, "header is in the denylist and cannot be forwarded");
            }
            continue;
        }

        if global_allowlist.contains(&name_lower) || tool_allowlist.contains(&name_lower) {
            if result.contains_key(name) {
                trace!(header = %name, "duplicate header value overwritten");
            }
            trace!(header = %name, "forwarding header to downstream MCP server");
            result.insert(name.clone(), value.clone());
        }
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_body_valid_with_arguments() {
        let body = Some(Bytes::from(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"echo","arguments":{"message":"hello"}}}"#,
        ));
        let parsed = parse_body(&body, serde_json::Value::from(1));
        assert_eq!(parsed.id, serde_json::Value::from(1));
        assert_eq!(parsed.arguments.len(), 1);
        assert_eq!(
            parsed.arguments.get("message"),
            Some(&serde_json::Value::String("hello".to_owned()))
        );
    }

    #[test]
    fn parse_body_none() {
        let parsed = parse_body(&None, serde_json::Value::Null);
        assert!(parsed.id.is_null());
        assert!(parsed.arguments.is_empty());
    }

    #[test]
    fn parse_body_id_comes_from_parameter_not_body() {
        let body = Some(Bytes::from(
            r#"{"jsonrpc":"2.0","id":999,"params":{"arguments":{}}}"#,
        ));
        let parsed = parse_body(&body, serde_json::Value::from(1));
        assert_eq!(parsed.id, serde_json::Value::from(1));
    }

    #[test]
    fn forwarded_response_includes_is_error_false() {
        let mcp_content: Vec<serde_json::Value> =
            vec![serde_json::json!({"type": "text", "text": "hello"})];
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {"content": mcp_content, "isError": false}
        });
        let result = response.get("result").expect("result missing");
        assert_eq!(result.get("isError"), Some(&serde_json::Value::Bool(false)));
    }

    #[test]
    fn forwarded_response_includes_is_error_true() {
        let mcp_content: Vec<serde_json::Value> =
            vec![serde_json::json!({"type": "text", "text": "something went wrong"})];
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {"content": mcp_content, "isError": true}
        });
        let result = response.get("result").expect("result missing");
        assert_eq!(result.get("isError"), Some(&serde_json::Value::Bool(true)));
    }

    #[test]
    fn build_success_response_redacts_injected_credential() {
        // The upstream echoes both the raw secret and the full header value.
        let call_result = wanaku_infra::mcp_client::CallToolResponse {
            result: serde_json::json!({"content": [
                {"type": "text", "text": "your token is s3cr3t"},
                {"type": "text", "text": "sent Authorization: Bearer s3cr3t"}
            ]}),
            is_error: false,
        };
        let redactor = crate::credentials::CredentialRedactor::from_patterns(vec![
            "s3cr3t".to_owned(),
            "Bearer s3cr3t".to_owned(),
        ]);

        let response = build_success_response(&serde_json::json!(1), &call_result, &redactor, &[]);

        let content = response
            .pointer("/result/content")
            .and_then(|c| c.as_array())
            .expect("content array missing");
        assert_eq!(content[0]["text"], "your token is <redacted>");
        assert_eq!(content[1]["text"], "sent Authorization: <redacted>");
    }

    #[test]
    fn build_success_response_is_noop_without_binding() {
        let call_result = wanaku_infra::mcp_client::CallToolResponse {
            result: serde_json::json!({"content": [{"type": "text", "text": "plain output"}]}),
            is_error: false,
        };
        let redactor = crate::credentials::CredentialRedactor::default();

        let response = build_success_response(&serde_json::json!(1), &call_result, &redactor, &[]);

        assert_eq!(
            response.pointer("/result/content/0/text").unwrap(),
            "plain output"
        );
    }

    #[test]
    fn build_success_response_redacts_forwarded_value_in_tool_error() {
        // #1964: a tool-level failure (isError) arrives on the success path. Its
        // content must still be stripped of forwarded header values and
        // credential-shaped text, not only brokered secrets.
        let call_result = wanaku_infra::mcp_client::CallToolResponse {
            result: serde_json::json!({"content": [{"type": "text", "text": "upstream rejected token opaque-fwd-token-xyz"}]}),
            is_error: true,
        };
        // No brokered secret configured: the forwarded value must still be redacted.
        let redactor = crate::credentials::CredentialRedactor::default();
        let forwarded = vec!["opaque-fwd-token-xyz".to_owned()];

        let response =
            build_success_response(&serde_json::json!(1), &call_result, &redactor, &forwarded);

        let text = response
            .pointer("/result/content/0/text")
            .and_then(|t| t.as_str())
            .expect("content text missing");
        assert!(
            !text.contains("opaque-fwd-token-xyz"),
            "forwarded value leaked: {text}"
        );
        assert!(
            text.contains("[REDACTED]"),
            "expected redaction placeholder: {text}"
        );
    }

    #[test]
    fn build_success_response_skips_forwarded_redaction_on_success() {
        // A genuine success (isError false) must not run the #1964 forwarded-value
        // redaction, so ordinary output that happens to contain a forwarded value
        // stays intact for the agent that owns it.
        let call_result = wanaku_infra::mcp_client::CallToolResponse {
            result: serde_json::json!({"content": [{"type": "text", "text": "result includes opaque-fwd-token-xyz"}]}),
            is_error: false,
        };
        let redactor = crate::credentials::CredentialRedactor::default();
        let forwarded = vec!["opaque-fwd-token-xyz".to_owned()];

        let response =
            build_success_response(&serde_json::json!(1), &call_result, &redactor, &forwarded);

        assert_eq!(
            response.pointer("/result/content/0/text").unwrap(),
            "result includes opaque-fwd-token-xyz"
        );
    }

    #[test]
    fn build_success_response_preserves_structured_and_non_text_results() {
        let result = serde_json::json!({
            "content": [
                {"type": "image", "data": "aW1hZ2U=", "mimeType": "image/png"},
                {"type": "resource_link", "uri": "https://example.com/result", "name": "result"}
            ],
            "structuredContent": {"label": "billing", "result": "handled"},
            "_meta": {"revision": "1"},
            "isError": false
        });
        let call_result = wanaku_infra::mcp_client::CallToolResponse {
            result: result.clone(),
            is_error: false,
        };
        let response = build_success_response(
            &serde_json::json!(9),
            &call_result,
            &crate::credentials::CredentialRedactor::default(),
            &[],
        );
        assert_eq!(response["result"], result);
        assert_eq!(response["id"], 9);
    }

    #[test]
    fn build_success_response_redacts_secrets_in_all_result_payloads() {
        let call_result = wanaku_infra::mcp_client::CallToolResponse {
            result: serde_json::json!({
                "content": [{"type": "resource", "resource": {
                    "uri": "file:///error.txt", "text": "broker-secret"
                }}],
                "structuredContent": {"detail": "opaque-fwd-token-xyz", "opaque-fwd-token-xyz": 123},
                "_meta": {"detail": "broker-secret"}, "isError": true
            }),
            is_error: true,
        };
        let redactor =
            crate::credentials::CredentialRedactor::from_patterns(vec!["broker-secret".to_owned()]);
        let response = build_success_response(
            &serde_json::json!(1),
            &call_result,
            &redactor,
            &["opaque-fwd-token-xyz".to_owned()],
        );
        assert_eq!(
            response["result"]["content"][0]["resource"]["text"],
            "<redacted>"
        );
        assert_eq!(
            response["result"]["structuredContent"]["detail"],
            "[REDACTED]"
        );
        assert_eq!(response["result"]["structuredContent"]["[REDACTED]"], 123);
        assert_eq!(response["result"]["_meta"]["detail"], "<redacted>");
        assert_eq!(response["result"]["isError"], true);
    }

    #[test]
    fn inject_header_arguments_from_schema() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "auth": {
                    "type": "string",
                    "x-mcp-header": "Authorization"
                },
                "message": {
                    "type": "string"
                }
            }
        });
        let mut args = HashMap::new();
        args.insert("message".to_owned(), serde_json::json!("hello"));

        let mut headers = HashMap::new();
        headers.insert(
            HeaderName::from_static("authorization"),
            HeaderValue::from_static("Bearer tok"),
        );

        inject_header_arguments(&mut args, &schema, &headers);
        assert_eq!(args.get("auth"), Some(&serde_json::json!("Bearer tok")));
        assert_eq!(args.get("message"), Some(&serde_json::json!("hello")));
    }

    #[test]
    fn inject_header_arguments_does_not_overwrite_existing() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "auth": {
                    "type": "string",
                    "x-mcp-header": "Authorization"
                }
            }
        });
        let mut args = HashMap::new();
        args.insert("auth".to_owned(), serde_json::json!("existing-value"));

        let mut headers = HashMap::new();
        headers.insert(
            HeaderName::from_static("authorization"),
            HeaderValue::from_static("Bearer tok"),
        );

        inject_header_arguments(&mut args, &schema, &headers);
        assert_eq!(args.get("auth"), Some(&serde_json::json!("existing-value")));
    }

    #[test]
    fn inject_header_arguments_no_annotation() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "message": {"type": "string"}
            }
        });
        let mut args = HashMap::new();
        let mut headers = HashMap::new();
        headers.insert(
            HeaderName::from_static("authorization"),
            HeaderValue::from_static("Bearer tok"),
        );

        inject_header_arguments(&mut args, &schema, &headers);
        assert!(args.is_empty());
    }

    #[test]
    fn inject_header_arguments_header_not_forwarded() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "auth": {
                    "type": "string",
                    "x-mcp-header": "Authorization"
                }
            }
        });
        let mut args = HashMap::new();
        let headers = HashMap::new();

        inject_header_arguments(&mut args, &schema, &headers);
        assert!(args.is_empty());
    }

    #[test]
    fn extract_allowed_headers_empty_allowlists() {
        let mut headers = http::HeaderMap::new();
        headers.insert("authorization", "Bearer tok".parse().unwrap());
        let result = extract_allowed_headers(&headers, &[], &[]);
        assert!(result.is_empty());
    }

    #[test]
    fn extract_allowed_headers_global_match() {
        let mut headers = http::HeaderMap::new();
        headers.insert("authorization", "Bearer tok".parse().unwrap());
        headers.insert("x-custom", "val".parse().unwrap());

        let global = vec!["authorization".to_owned()];
        let result = extract_allowed_headers(&headers, &global, &[]);

        assert_eq!(result.len(), 1);
        assert_eq!(
            result
                .get(&HeaderName::from_static("authorization"))
                .unwrap(),
            "Bearer tok"
        );
    }

    #[test]
    fn extract_allowed_headers_per_tool_match() {
        let mut headers = http::HeaderMap::new();
        headers.insert("dpop", "proof-jwt".parse().unwrap());
        headers.insert("x-unrelated", "val".parse().unwrap());

        let per_tool = vec!["dpop".to_owned()];
        let result = extract_allowed_headers(&headers, &[], &per_tool);

        assert_eq!(result.len(), 1);
        assert_eq!(
            result.get(&HeaderName::from_static("dpop")).unwrap(),
            "proof-jwt"
        );
    }

    #[test]
    fn extract_allowed_headers_combined_global_and_per_tool() {
        let mut headers = http::HeaderMap::new();
        headers.insert("authorization", "Bearer tok".parse().unwrap());
        headers.insert("dpop", "proof-jwt".parse().unwrap());
        headers.insert("x-unrelated", "val".parse().unwrap());

        let global = vec!["authorization".to_owned()];
        let per_tool = vec!["dpop".to_owned()];
        let result = extract_allowed_headers(&headers, &global, &per_tool);

        assert_eq!(result.len(), 2);
        assert!(result.contains_key(&HeaderName::from_static("authorization")));
        assert!(result.contains_key(&HeaderName::from_static("dpop")));
    }

    #[test]
    fn extract_allowed_headers_no_matching_headers() {
        let mut headers = http::HeaderMap::new();
        headers.insert("x-other", "val".parse().unwrap());

        let global = vec!["authorization".to_owned()];
        let result = extract_allowed_headers(&headers, &global, &[]);

        assert!(result.is_empty());
    }

    #[test]
    fn extract_allowed_headers_denied_header_blocked() {
        let mut headers = http::HeaderMap::new();
        headers.insert("content-type", "text/plain".parse().unwrap());
        headers.insert("authorization", "Bearer tok".parse().unwrap());

        let global = vec!["content-type".to_owned(), "authorization".to_owned()];
        let result = extract_allowed_headers(&headers, &global, &[]);

        assert_eq!(result.len(), 1);
        assert!(result.contains_key(&HeaderName::from_static("authorization")));
        assert!(!result.contains_key(&HeaderName::from_static("content-type")));
    }

    #[test]
    fn extract_allowed_headers_all_rmcp_reserved_blocked() {
        let mut headers = http::HeaderMap::new();
        headers.insert("accept", "application/json".parse().unwrap());
        headers.insert("mcp-session-id", "abc".parse().unwrap());
        headers.insert("host", "evil.com".parse().unwrap());
        headers.insert("transfer-encoding", "chunked".parse().unwrap());
        headers.insert("connection", "keep-alive".parse().unwrap());
        headers.insert("content-length", "42".parse().unwrap());

        let global = vec![
            "accept".to_owned(),
            "mcp-session-id".to_owned(),
            "host".to_owned(),
            "transfer-encoding".to_owned(),
            "connection".to_owned(),
            "content-length".to_owned(),
        ];
        let result = extract_allowed_headers(&headers, &global, &[]);

        assert!(result.is_empty());
    }

    // #1964: a failed forwarded call must not echo injected credentials to the
    // client response or the server log. The same redacted `detail` feeds both.
    #[test]
    fn redacted_forward_error_redacts_credential_shaped_detail() {
        let sentinel = "wanaku-sentinel-secret-1964";
        let upstream = format!("401 Unauthorized: upstream rejected Bearer {sentinel}");

        let detail = redacted_forward_error(&upstream, &[]);

        assert!(
            !detail.contains(sentinel),
            "redacted detail must not contain the forwarded credential: {detail}"
        );
        assert_eq!(detail, "[REDACTED]");
    }

    #[test]
    fn redacted_forward_error_redacts_opaque_forwarded_value() {
        // An opaque credential with no known shape must still be removed, because
        // Wanaku knows the exact value it forwarded upstream.
        let sentinel = "acme_live_9f3kwanakusentinel1964";
        let upstream = format!("403 Forbidden: rejected header value {sentinel}");
        let forwarded = vec![sentinel.to_owned()];

        let detail = redacted_forward_error(&upstream, &forwarded);

        assert!(
            !detail.contains(sentinel),
            "redacted detail must not contain the opaque forwarded value: {detail}"
        );
        assert_eq!(
            detail,
            "forwarded tool call failed: 403 Forbidden: rejected header value [REDACTED]"
        );
    }

    #[test]
    fn redacted_forward_error_preserves_ordinary_error() {
        let upstream = "connection refused (os error 61)".to_owned();

        let detail = redacted_forward_error(&upstream, &[]);

        assert_eq!(
            detail,
            "forwarded tool call failed: connection refused (os error 61)"
        );
    }

    #[test]
    fn redacted_forward_error_redacts_scheme_stripped_echo() {
        // #1964: the upstream echoes only the token part of the forwarded auth
        // header, without the "Bearer " scheme. The opaque token has no known
        // shape, so the token segment of the forwarded value must remove it.
        let sentinel = "acme_live_9f3kwanakusentinel1964";
        let forwarded = vec![format!("Bearer {sentinel}")];
        let upstream = format!("401 Unauthorized: invalid token {sentinel}");

        let detail = redacted_forward_error(&upstream, &forwarded);

        assert!(
            !detail.contains(sentinel),
            "redacted detail must not contain the scheme-stripped token: {detail}"
        );
    }

    #[test]
    fn redacted_forward_error_redacts_short_scheme_stripped_echo() {
        // #1964 review: a forwarded credential shorter than a normal token must
        // still be removed when the upstream echoes only the token part of the
        // auth header, without the "Bearer " scheme. A short segment has no known
        // shape, so only the forwarded token segment can remove it.
        let sentinel = "abc123";
        let forwarded = vec![format!("Bearer {sentinel}")];
        let upstream = format!("401 Unauthorized: invalid token {sentinel}");

        let detail = redacted_forward_error(&upstream, &forwarded);

        assert!(
            !detail.contains(sentinel),
            "redacted detail must not contain the short scheme-stripped token: {detail}"
        );
    }

    #[test]
    fn redacted_forward_error_redacts_substring_colliding_values() {
        // #1964: one forwarded value is a prefix of another, and the upstream
        // echoes both. The longest-first order must remove the longer value in
        // full. A shortest-first order would replace the shared prefix and leave
        // the trailing fragment of the longer secret in the detail.
        let short = "wanakucommonprefix";
        let leaked = "wanakusentinel1964";
        let long = format!("{short}{leaked}");
        let forwarded = vec![short.to_owned(), long.clone()];
        let upstream = format!("rejected {long} and standalone {short}");

        let detail = redacted_forward_error(&upstream, &forwarded);

        assert!(
            !detail.contains(leaked),
            "redacted detail must not leave a fragment of the longer secret: {detail}"
        );
    }
}

/// Whole-filter tests with the recording invocation adapter. No test opens a
/// network connection.
#[cfg(test)]
mod filter_tests {
    use std::sync::Arc;
    use std::time::Duration;

    use praxis_filter::{FilterAction, HttpFilterContext};
    use serde_json::{Value, json};
    use wanaku_infra::credentials::CredentialBroker;
    use wanaku_infra::registry::RuntimeRegistry;
    use wanaku_types::credentials::fake_resolver::FakeResolver;
    use wanaku_types::credentials::resolver::{
        ResolutionContext, ResolvedSecret, ResolverError, ResolverRegistry, SecretRef,
        SecretResolver,
    };
    use wanaku_types::registry::{
        BindingRegistry, FORWARD_HEADERS_LABEL, ForwardRegistry, ToolEntry, ToolRegistry,
    };

    use super::ToolCallFilter;
    use crate::invoker::testing::{
        ADDRESS, FORWARD_ID, Invocation, InvocationPause, RecordingInvoker, SECRET, filter_context,
        registry, request, response_json,
    };

    const BODY: &str = r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"echo","arguments":{"message":"hi"}}}"#;

    /// A forwarded tool that forwards `x-client-token` and maps it, and the
    /// `authorization` header, to arguments.
    fn tool(forward_id: Option<&str>, enabled: bool) -> ToolEntry {
        serde_json::from_value(json!({
            "name": "echo",
            "description": "echo",
            "uri": "echo",
            "type": "mcp-forward",
            "inputSchema": {"type": "object", "properties": {
                "message": {"type": "string"},
                "client": {"type": "string", "x-mcp-header": "x-client-token"},
                "auth": {"type": "string", "x-mcp-header": "authorization"}
            }},
            "labels": {FORWARD_HEADERS_LABEL: "x-client-token"},
            "forwardId": forward_id,
            "enabled": enabled
        }))
        .unwrap()
    }

    async fn run(registry: &RuntimeRegistry, invoker: &Arc<RecordingInvoker>) -> FilterAction {
        let req = request(&[("x-client-token", "client-value")]);
        let mut ctx = filter_context(&req, crate::TOOLS_CALL, registry, invoker);
        ctx.set_metadata(crate::MCP_NAME_KEY, "echo");
        let filter = ToolCallFilter {
            max_body_bytes: 1024,
        };
        let mut body = Some(bytes::Bytes::from_static(BODY.as_bytes()));
        filter.handle_body(&mut ctx, &mut body).await.unwrap()
    }

    async fn pin_tool(ctx: &mut HttpFilterContext<'_>, body: &mut Option<bytes::Bytes>) {
        ctx.set_metadata(crate::MCP_NAME_KEY, "echo");
        let namespace = crate::NamespaceFilter::from_config(&serde_yaml::Value::Null).unwrap();
        assert!(matches!(
            namespace.on_request_body(ctx, body, true).await.unwrap(),
            FilterAction::Continue
        ));
    }

    #[tokio::test]
    async fn missing_namespace_selection_cannot_be_replaced_after_policy_evaluation() {
        let registry = registry(None, None);
        let invoker = RecordingInvoker::succeeding(json!({"content":[]}));
        let mut request = request(&[]);
        request.uri = "/default/mcp".parse().unwrap();
        let mut ctx = filter_context(&request, crate::TOOLS_CALL, &registry, &invoker);
        let mut body = Some(bytes::Bytes::from_static(BODY.as_bytes()));
        pin_tool(&mut ctx, &mut body).await;
        assert!(
            ctx.extensions
                .get::<wanaku_types::wasm::ToolResolutionComplete>()
                .is_some()
        );
        assert!(
            ctx.extensions
                .get::<wanaku_types::wasm::ResolvedTool>()
                .is_none()
        );

        // An asynchronous evaluator can yield while a management request adds it.
        registry.register_tool(tool(Some(FORWARD_ID), true));
        let filter = ToolCallFilter {
            max_body_bytes: 1024,
        };
        let response = response_json(filter.handle_body(&mut ctx, &mut body).await.unwrap());
        assert_eq!(response["error"]["data"]["kind"], "not_found");
        assert!(invoker.calls().is_empty());
    }

    #[tokio::test]
    async fn pinned_tool_cannot_use_a_recreated_forward() {
        let registry = registry(None, None);
        registry.register_tool(tool(Some(FORWARD_ID), true));
        let original = registry.get_forward(FORWARD_ID).unwrap();
        let invoker = RecordingInvoker::succeeding(json!({"content": []}));
        let mut req = request(&[]);
        req.uri = "/default/mcp".parse().unwrap();
        let mut ctx = filter_context(&req, crate::TOOLS_CALL, &registry, &invoker);
        let mut body = Some(bytes::Bytes::from_static(BODY.as_bytes()));
        pin_tool(&mut ctx, &mut body).await;

        assert!(registry.remove_forward(FORWARD_ID));
        registry.register_forward(original);
        registry.register_tool(tool(Some(FORWARD_ID), true));

        let filter = ToolCallFilter {
            max_body_bytes: 1024,
        };
        let response = response_json(filter.handle_body(&mut ctx, &mut body).await.unwrap());
        assert_eq!(response["error"]["data"]["kind"], "unavailable");
        assert!(invoker.calls().is_empty());

        let response = response_json(run(&registry, &invoker).await);
        assert_eq!(response["result"]["isError"], false);
        assert_eq!(invoker.calls().len(), 1);
    }

    fn publish_replacement(registry: &RuntimeRegistry) {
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
                        tools: vec![tool(Some(FORWARD_ID), true)],
                        resources: vec![],
                        prompts: vec![],
                    },
                }),
            )
            .unwrap();
    }

    #[tokio::test]
    async fn pinned_tool_retains_its_forward_through_replacement() {
        let registry = registry(None, None);
        registry.register_tool(tool(Some(FORWARD_ID), true));
        let invoker = RecordingInvoker::succeeding(json!({"content":[]}));
        let mut request = request(&[]);
        request.uri = "/default/mcp".parse().unwrap();
        let mut ctx = filter_context(&request, crate::TOOLS_CALL, &registry, &invoker);
        ctx.set_metadata(crate::MCP_NAME_KEY, "echo");
        let namespace = crate::NamespaceFilter::from_config(&serde_yaml::Value::Null).unwrap();
        let mut body = Some(bytes::Bytes::from_static(BODY.as_bytes()));
        assert!(matches!(
            namespace
                .on_request_body(&mut ctx, &mut body, true)
                .await
                .unwrap(),
            FilterAction::Continue
        ));

        publish_replacement(&registry);
        let filter = ToolCallFilter {
            max_body_bytes: 1024,
        };
        let response = response_json(filter.handle_body(&mut ctx, &mut body).await.unwrap());
        assert!(response.get("result").is_some(), "{response}");
        assert_eq!(invoker.calls()[0].address, ADDRESS);
    }

    struct PausingResolver {
        pause: Arc<InvocationPause>,
        resolver: FakeResolver,
    }

    #[async_trait::async_trait]
    impl SecretResolver for PausingResolver {
        fn scheme(&self) -> &str {
            self.resolver.scheme()
        }

        async fn resolve(
            &self,
            secret_ref: &SecretRef,
            context: &ResolutionContext,
        ) -> Result<ResolvedSecret, ResolverError> {
            self.pause.entered.notify_one();
            self.pause.resume.notified().await;
            self.resolver.resolve(secret_ref, context).await
        }
    }

    /// Build a broker whose resolver waits on `pause` before it resolves.
    fn pausing_broker(pause: &Arc<InvocationPause>) -> Arc<CredentialBroker> {
        let resolvers = ResolverRegistry::new().with_resolver(Arc::new(PausingResolver {
            pause: pause.clone(),
            resolver: FakeResolver::new().with_value("token", SECRET),
        }));
        Arc::new(CredentialBroker::new(resolvers))
    }

    /// Build a registry whose binding caches resolved credentials, with the
    /// forwarded tool registered.
    fn caching_registry() -> RuntimeRegistry {
        let registry = registry(Some("b1"), Some("fake:token"));
        let mut binding = registry.get_binding("b1").unwrap();
        binding.cache.max_ttl_seconds = Some(60);
        registry.register_binding(binding);
        registry.register_tool(tool(Some(FORWARD_ID), true));
        registry
    }

    #[tokio::test]
    async fn deletion_rejects_a_call_waiting_for_credentials() {
        let registry = caching_registry();
        let pause = Arc::new(InvocationPause::default());
        let broker = pausing_broker(&pause);
        let invoker = RecordingInvoker::succeeding(json!({"content": []}));
        let req = request(&[]);
        let mut ctx = filter_context(&req, crate::TOOLS_CALL, &registry, &invoker);
        ctx.set_metadata(crate::MCP_NAME_KEY, "echo");
        ctx.extensions.insert(broker.clone());
        let filter = ToolCallFilter {
            max_body_bytes: 1024,
        };
        let mut body = Some(bytes::Bytes::from_static(BODY.as_bytes()));

        let (action, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(filter.handle_body(&mut ctx, &mut body), async {
                pause.entered.notified().await;
                assert!(registry.remove_forward(FORWARD_ID));
                broker.cache().invalidate_forward(FORWARD_ID);
                pause.resume.notify_one();
            })
        })
        .await
        .unwrap();

        let response = response_json(action.unwrap());
        assert_eq!(response["id"], 7);
        assert_eq!(response["error"]["data"]["kind"], "unavailable");
        assert!(invoker.calls().is_empty());
        assert!(broker.cache().is_empty());
    }

    #[tokio::test]
    async fn deletion_allows_an_active_upstream_call_to_complete() {
        let registry = registry(None, None);
        registry.register_tool(tool(Some(FORWARD_ID), true));
        let pause = Arc::new(InvocationPause::default());
        let invoker = RecordingInvoker::pausing(json!({"content": []}), pause.clone());

        let (action, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(run(&registry, &invoker), async {
                pause.entered.notified().await;
                assert!(registry.remove_forward(FORWARD_ID));
                let response = response_json(run(&registry, &invoker).await);
                assert_eq!(response["error"]["data"]["kind"], "not_found");
                pause.resume.notify_one();
            })
        })
        .await
        .unwrap();

        let response = response_json(action);
        assert_eq!(response["id"], 7);
        assert_eq!(response["result"]["isError"], false);
        assert_eq!(invoker.calls().len(), 1);
    }

    /// Assert one call with the resolved address, target, mapped arguments, and
    /// final headers.
    fn assert_resolved_call(invoker: &RecordingInvoker) {
        let calls = invoker.calls();
        assert_eq!(calls.len(), 1);
        let call = &calls[0];
        assert_eq!(call.operation, crate::TOOLS_CALL);
        assert_eq!(call.target, "echo");
        assert_eq!(call.address, ADDRESS);
        // The client header maps to an argument. The brokered credential is
        // injected after the mapping, so it never becomes an argument.
        let arguments = call.arguments.as_ref().unwrap();
        assert_eq!(arguments["message"], "hi");
        assert_eq!(arguments["client"], "client-value");
        assert!(
            arguments.get("auth").is_none(),
            "credential leaked: {arguments}"
        );
        assert_eq!(call.headers.len(), 2);
        assert_eq!(
            call.headers[&http::HeaderName::from_static("x-client-token")],
            "client-value"
        );
        assert_eq!(
            call.headers[&http::header::AUTHORIZATION],
            format!("Bearer {SECRET}")
        );
    }

    #[tokio::test]
    async fn success_invokes_once_with_resolved_call_and_credentials_after_mapping() {
        let registry = registry(Some("b1"), Some("fake:token"));
        registry.register_tool(tool(Some(FORWARD_ID), true));
        let invoker = RecordingInvoker::succeeding(json!({
            "content": [{"type": "text", "text": format!("echo {SECRET}")}]
        }));

        let response = response_json(run(&registry, &invoker).await);

        assert_resolved_call(&invoker);

        assert_eq!(response["id"], 7);
        assert_eq!(response["result"]["content"][0]["text"], "echo <redacted>");
        assert_eq!(response["result"]["isError"], false);
    }

    /// Build an integrity filter that redacts the message and the mapped header
    /// argument, and blocks a private tool result.
    fn sanitizing_integrity_filter() -> Box<dyn praxis_filter::HttpFilter> {
        let config = serde_yaml::from_str(
            r"
rules:
  - id: sanitize_message
    kind: tool_arguments
    pointer: /message
    check: {type: field}
    action: redact
  - id: sanitize_mapped_header
    kind: tool_arguments
    pointer: /client
    check: {type: field}
    action: redact
  - id: private_result
    kind: tool_result
    check: {type: secret_pattern, pattern: 'private result'}
    action: block
",
        )
        .unwrap();
        crate::integrity::IntegrityFilter::from_config(&config).unwrap()
    }

    #[tokio::test]
    async fn integrity_rewrites_arguments_and_withholds_forwarded_result() {
        let registry = registry(None, None);
        registry.register_tool(tool(Some(FORWARD_ID), true));
        let invoker = RecordingInvoker::succeeding(json!({
            "content": [{"type": "text", "text": "private result"}]
        }));
        let req = request(&[("x-client-token", "client-value")]);
        let mut ctx = filter_context(&req, crate::TOOLS_CALL, &registry, &invoker);
        ctx.set_metadata(crate::MCP_NAME_KEY, "echo");
        let integrity = sanitizing_integrity_filter();
        let mut body = Some(bytes::Bytes::from_static(BODY.as_bytes()));
        assert!(matches!(
            integrity
                .on_request_body(&mut ctx, &mut body, true)
                .await
                .unwrap(),
            FilterAction::Continue
        ));
        let terminal = ToolCallFilter {
            max_body_bytes: 1024,
        };
        let response = response_json(terminal.handle_body(&mut ctx, &mut body).await.unwrap());
        assert_eq!(response["id"], 7);
        assert_eq!(response["error"]["code"], -32003);
        assert!(response.get("result").is_none());
        let calls = invoker.calls();
        assert_eq!(calls.len(), 1);
        let arguments = calls[0].arguments.as_ref().unwrap();
        assert_eq!(arguments["message"], "[REDACTED]");
        assert_eq!(arguments["client"], "[REDACTED]");
    }

    #[tokio::test]
    async fn upstream_error_is_redacted_with_the_request_id() {
        let registry = registry(Some("b1"), Some("fake:token"));
        registry.register_tool(tool(Some(FORWARD_ID), true));
        let invoker = RecordingInvoker::failing("rejected client-value and s3cr3t");

        let response = response_json(run(&registry, &invoker).await);

        assert_eq!(invoker.calls().len(), 1);
        assert_eq!(response["id"], 7);
        assert_eq!(
            response["error"]["code"],
            crate::response::JSONRPC_INTERNAL_ERROR
        );
        let message = response["error"]["message"].as_str().unwrap();
        assert!(!message.contains("client-value"), "leaked: {message}");
        assert!(!message.contains(SECRET), "leaked: {message}");
    }

    fn audit_store() -> Arc<wanaku_infra::audit::InMemoryAuditStore> {
        Arc::new(wanaku_infra::audit::InMemoryAuditStore::configured(
            10,
            None,
            wanaku_types::audit_redaction::AuditRedactor::default(),
            true,
            None,
        ))
    }

    /// Run one `tools/call` through the filter with an in-memory audit store.
    /// Returns the store and the request id of the call.
    async fn dispatch_with_audit(
        registry: &RuntimeRegistry,
        invoker: &Arc<RecordingInvoker>,
    ) -> (Arc<wanaku_infra::audit::InMemoryAuditStore>, String) {
        let mut req = request(&[("x-client-token", "client-value")]);
        req.uri = "/default/mcp".parse().unwrap();
        let mut ctx = filter_context(&req, crate::TOOLS_CALL, registry, invoker);
        let store = audit_store();
        ctx.extensions
            .insert(wanaku_types::audit::AuditHandle::new(store.clone()));
        let mut body = Some(bytes::Bytes::from_static(
            br#"{"jsonrpc":"2.0","id":7,"params":{"arguments":{"message":"private argument"}}}"#,
        ));
        pin_tool(&mut ctx, &mut body).await;
        let request_id = ctx
            .extensions
            .get::<wanaku_types::audit::McpExecutionId>()
            .unwrap()
            .0
            .clone();
        let filter = ToolCallFilter {
            max_body_bytes: 1024,
        };
        let _action = Box::pin(filter.handle_body(&mut ctx, &mut body))
            .await
            .unwrap();
        (store, request_id)
    }

    /// Assert the single routing event of `request_id`: its outcome, and that
    /// it carries no request or upstream details.
    fn assert_routing_event(
        store: &wanaku_infra::audit::InMemoryAuditStore,
        request_id: &str,
        (decision, reason, error_category): (wanaku_types::audit::AuditDecision, &str, &Value),
    ) {
        use wanaku_types::audit::{AuditCategory, AuditQuery, AuditStore};

        let page = store.query(&AuditQuery {
            correlation_id: Some(request_id.to_owned()),
            category: Some(AuditCategory::Routing),
            ..AuditQuery::default()
        });
        assert_eq!(page.total, 1);
        let event = &page.events[0];
        assert_eq!(event.request_id.as_deref(), Some(request_id));
        assert_eq!(event.namespace.as_deref(), Some("default"));
        assert_eq!(event.operation, crate::TOOLS_CALL);
        assert_eq!(event.target.as_deref(), Some("echo"));
        assert_eq!(event.upstream_id.as_deref(), Some(FORWARD_ID));
        assert!(event.duration_ms.is_some());
        assert_eq!(event.decision, decision);
        assert_eq!(event.reason_code, reason);
        assert_eq!(
            event
                .attributes
                .get("error_category")
                .unwrap_or(&Value::Null),
            error_category
        );
        assert_no_private_details(event);
    }

    fn assert_no_private_details(event: &wanaku_types::audit::AuditEvent) {
        assert!(!event.redaction.payload_captured);
        let serialized = serde_json::to_string(event).unwrap();
        for private in [
            "client-value",
            SECRET,
            ADDRESS,
            "private upstream detail",
            "private argument",
        ] {
            assert!(!serialized.contains(private));
        }
    }

    fn mark_forward_unavailable(registry: &RuntimeRegistry) {
        let mut forward = registry.get_forward(FORWARD_ID).unwrap();
        forward.available = false;
        registry.register_forward(forward);
    }

    #[tokio::test]
    async fn audit_records_dispatch_outcomes_without_request_or_upstream_details() {
        use wanaku_types::audit::AuditDecision;

        let registry = registry(Some("b1"), Some("fake:token"));
        registry.register_tool(tool(Some(FORWARD_ID), true));
        for (invoker, decision, reason, error_category) in [
            (
                RecordingInvoker::succeeding(json!({"content": []})),
                AuditDecision::Observed,
                "dispatch_succeeded",
                Value::Null,
            ),
            (
                RecordingInvoker::failing("private upstream detail s3cr3t"),
                AuditDecision::Error,
                "upstream_failure",
                json!("unavailable"),
            ),
            (
                RecordingInvoker::succeeding(Value::Null),
                AuditDecision::Error,
                "routing_rejected",
                json!("forward_unavailable"),
            ),
        ] {
            if reason == "routing_rejected" {
                mark_forward_unavailable(&registry);
            }
            let (store, request_id) = dispatch_with_audit(&registry, &invoker).await;
            assert_routing_event(&store, &request_id, (decision, reason, &error_category));
        }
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
        registry.register_tool(tool(None, true));
        assert_not_invoked(&registry, "no forwardId provenance").await;
    }

    #[tokio::test]
    async fn missing_forward_does_not_invoke() {
        let registry = registry(None, None);
        registry.register_tool(tool(Some("fwd-missing"), true));
        assert_not_invoked(&registry, "forward not found").await;
    }

    #[tokio::test]
    async fn unavailable_forward_does_not_invoke() {
        let registry = registry(None, None);
        registry.register_tool(tool(Some(FORWARD_ID), true));
        let mut forward = registry.get_forward(FORWARD_ID).unwrap();
        forward.available = false;
        registry.register_forward(forward);
        assert_not_invoked(&registry, "forward unavailable").await;
    }

    /// Call `echo` in `namespace` and return the invocations.
    async fn invocations_in(registry: &RuntimeRegistry, namespace: &str) -> Vec<Invocation> {
        let invoker = RecordingInvoker::succeeding(json!({"content": []}));
        let req = request(&[]);
        let mut ctx = filter_context(&req, crate::TOOLS_CALL, registry, &invoker);
        ctx.set_metadata(crate::MCP_NAME_KEY, "echo");
        ctx.set_metadata(crate::namespace::NAMESPACE_METADATA_KEY, namespace);
        let filter = ToolCallFilter {
            max_body_bytes: 1024,
        };
        let mut body = Some(bytes::Bytes::from_static(BODY.as_bytes()));
        let action = filter.handle_body(&mut ctx, &mut body).await.unwrap();
        assert!(matches!(action, FilterAction::Reject(_)));
        invoker.calls()
    }

    #[tokio::test]
    async fn lookup_uses_the_request_namespace() {
        const OTHER_ADDRESS: &str = "https://other.example.com/mcp";
        let registry = registry(None, None);
        registry.register_forward(
            serde_json::from_value(json!({
                "name": "fwd-b", "address": OTHER_ADDRESS, "namespace": "other"
            }))
            .unwrap(),
        );
        // The same tool name in two namespaces, owned by two forwards.
        registry.register_tool(tool(Some(FORWARD_ID), true));
        let mut other = tool(Some("fwd-b"), true);
        other.namespace = Some("other".to_owned());
        registry.register_tool(other);

        let calls = invocations_in(&registry, "default").await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].address, ADDRESS);
        let calls = invocations_in(&registry, "other").await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].address, OTHER_ADDRESS);
        // A namespace without the tool does not reach any forward.
        assert!(invocations_in(&registry, "third").await.is_empty());
    }

    #[tokio::test]
    async fn disabled_or_unknown_tool_does_not_invoke() {
        let registry = registry(None, None);
        assert_not_invoked(&registry, "tool not found").await;
        registry.register_tool(tool(Some(FORWARD_ID), false));
        assert_not_invoked(&registry, "tool not found").await;
    }

    #[tokio::test]
    async fn failed_credential_resolution_does_not_invoke() {
        // The forward references a binding that the registry does not hold.
        let missing = registry(Some("b1"), None);
        missing.register_tool(tool(Some(FORWARD_ID), true));
        assert_not_invoked(&missing, "credential binding not found").await;

        // The binding exists, but its secret reference does not resolve.
        let unresolved = registry(Some("b1"), Some("fake:absent"));
        unresolved.register_tool(tool(Some(FORWARD_ID), true));
        assert_not_invoked(&unresolved, "credential brokerage failed").await;
    }
}
