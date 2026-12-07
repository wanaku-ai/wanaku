use std::collections::HashMap;

use bytes::Bytes;
use praxis_filter::{FilterAction, FilterError, HttpFilterContext};
use tracing::{trace, warn};
use wanaku_infra::mcp_client::McpClientError;
use wanaku_infra::registry::{ForwardInvocation, RuntimeRegistry};
use wanaku_types::registry::PromptEntry;
use wanaku_types::wasm::HostErrorKind;

use crate::credentials::{ForwardTarget, open_forward_exchange, start_forward_call};
use crate::routing_audit::RoutingAudit;

crate::body_filter_boilerplate!(PromptGetFilter, "wanaku_prompt_get");

struct ParsedBody {
    id: serde_json::Value,
    name: Option<String>,
    arguments: serde_json::Map<String, serde_json::Value>,
    virtual_owner: Option<String>,
}

fn parse_body(body: &Option<Bytes>, json_rpc_id: serde_json::Value) -> ParsedBody {
    let params = crate::json_rpc::JsonRpcParams::parse(body);
    ParsedBody {
        id: json_rpc_id,
        name: params.name,
        arguments: params.arguments,
        virtual_owner: None,
    }
}

/// Parse the `prompts/get` body and read the prompt name. Returns the response
/// that ends the call when the name is missing.
fn parse_request(
    ctx: &HttpFilterContext<'_>,
    body: &Option<Bytes>,
    namespace: &str,
) -> Result<(ParsedBody, String), FilterAction> {
    let json_rpc_id =
        crate::response::json_rpc_id_from_metadata(ctx.get_metadata(crate::MCP_ID_KEY));
    let mut parsed = parse_body(body, json_rpc_id);
    parsed.virtual_owner = ctx
        .get_metadata(wanaku_types::VIRTUAL_NAMESPACE_METADATA_KEY)
        .map(|_| namespace.to_owned());

    match parsed.name.clone() {
        Some(prompt_name) => Ok((parsed, prompt_name)),
        None => {
            RoutingAudit::record_terminal(ctx, crate::PROMPTS_GET, "missing_target");
            Err(crate::response::json_rpc_error(
                &parsed.id,
                crate::response::JSONRPC_INVALID_PARAMS,
                "missing name in prompts/get",
            ))
        }
    }
}

/// Find the prompt in the registry, recording a terminal audit when the lookup fails.
fn lookup_prompt(
    ctx: &HttpFilterContext<'_>,
    namespace: &str,
    prompt_name: &str,
    id: &serde_json::Value,
) -> Result<(PromptEntry, Option<ForwardInvocation>), FilterAction> {
    let Some(registry) = ctx.extensions.get::<RuntimeRegistry>() else {
        tracing::error!("RuntimeRegistry not found in request extensions");
        RoutingAudit::record_terminal(ctx, crate::PROMPTS_GET, "registry_unavailable");
        return Err(crate::response::json_rpc_error(
            id,
            crate::response::JSONRPC_INTERNAL_ERROR,
            "internal error: registry unavailable",
        ));
    };

    registry
        .resolve_prompt(namespace, prompt_name)
        .ok_or_else(|| {
            warn!(prompt = %prompt_name, "prompt not found in registry");
            RoutingAudit::record_terminal(ctx, crate::PROMPTS_GET, "target_not_found");
            crate::response::json_rpc_host_error(
                id,
                crate::response::JSONRPC_INVALID_PARAMS,
                HostErrorKind::NotFound,
                &format!("prompt not found: {prompt_name}"),
            )
        })
}

/// Render the messages of a local prompt, with each `{argument}` placeholder
/// replaced by the argument value.
fn render_messages(
    prompt: &PromptEntry,
    arguments: &serde_json::Map<String, serde_json::Value>,
) -> Vec<serde_json::Value> {
    prompt
        .messages
        .iter()
        .map(|m| {
            let mut text = match &m.content {
                serde_json::Value::String(s) => s.clone(),
                other => other.to_string(),
            };

            for (key, value) in arguments {
                let placeholder = format!("{{{key}}}");
                let replacement = match value {
                    serde_json::Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                text = text.replace(&placeholder, &replacement);
            }

            serde_json::json!({
                "role": m.role,
                "content": {
                    "type": "text",
                    "text": text,
                }
            })
        })
        .collect()
}

/// The governed item of a forwarded `prompts/get`.
fn forward_target<'a>(
    prompt: &'a PromptEntry,
    prompt_name: &'a str,
    namespace: &'a str,
) -> ForwardTarget<'a> {
    ForwardTarget {
        operation: crate::PROMPTS_GET,
        kind: "prompt",
        audit_name: prompt_name,
        item: prompt_name,
        namespace,
        forward_id: prompt.forward_id.as_deref(),
    }
}

/// Build the response of a local prompt.
fn local_prompt(
    ctx: &HttpFilterContext<'_>,
    prompt_name: &str,
    prompt: &PromptEntry,
    parsed: &ParsedBody,
) -> FilterAction {
    let audit = RoutingAudit::start(
        ctx,
        crate::PROMPTS_GET,
        Some(prompt_name),
        None,
        "local_prompt",
    );
    let response = serde_json::json!({
        "jsonrpc": "2.0",
        "id": parsed.id,
        "result": {
            "description": prompt.description,
            "messages": render_messages(prompt, &parsed.arguments),
        }
    });

    let response_body = Bytes::from(response.to_string());
    RoutingAudit::finish(audit, None, false);
    FilterAction::Reject(crate::response::json_response(response_body))
}

impl PromptGetFilter {
    async fn handle_body(
        &self,
        ctx: &mut HttpFilterContext<'_>,
        body: &mut Option<Bytes>,
    ) -> Result<FilterAction, FilterError> {
        if ctx.get_metadata(crate::MCP_METHOD_KEY) != Some(crate::PROMPTS_GET) {
            return Ok(FilterAction::Continue);
        }

        let namespace = ctx
            .get_metadata(crate::namespace::NAMESPACE_METADATA_KEY)
            .unwrap_or(wanaku_types::registry::DEFAULT_NAMESPACE);
        let (parsed, prompt_name) = match parse_request(ctx, body, namespace) {
            Ok(request) => request,
            Err(action) => return Ok(action),
        };

        trace!(prompt = %prompt_name, namespace = %namespace, "handling MCP prompts/get request");

        let (prompt, invocation) = match lookup_prompt(ctx, namespace, &prompt_name, &parsed.id) {
            Ok(prompt) => prompt,
            Err(action) => return Ok(action),
        };

        let response = if prompt.messages.is_empty() && prompt.forward_id.is_some() {
            let target = forward_target(&prompt, &prompt_name, namespace);
            Box::pin(self.forward_get(ctx, &target, invocation.as_ref(), &parsed)).await?
        } else {
            local_prompt(ctx, &prompt_name, &prompt, &parsed)
        };
        Ok(crate::integrity::inspect_response(
            ctx,
            wanaku_types::integrity::ContentKind::PromptContents,
            response,
        )
        .await)
    }

    /// Open the upstream exchange of a forwarded prompt and get it.
    async fn forward_get(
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
        let prompt_name = target.item;
        trace!(prompt = %prompt_name, forward = %address, "forwarding prompts/get to remote MCP server");

        let arguments = (!parsed.arguments.is_empty()).then(|| parsed.arguments.clone());
        let result = exchange
            .invoker
            .get_prompt(
                &address,
                prompt_name,
                arguments,
                wanaku_infra::mcp_client::ForwardRequest {
                    headers: exchange.headers,
                    trace_meta: exchange.trace_meta,
                },
            )
            .await;
        let error_kind = result.as_ref().err().map(McpClientError::host_kind);
        RoutingAudit::finish(audit, error_kind, false);
        Ok(forwarded_response(
            prompt_name,
            parsed,
            result,
            &exchange.redactor,
        ))
    }
}

/// Build the response for a forwarded prompt get result.
fn forwarded_response(
    prompt_name: &str,
    parsed: &ParsedBody,
    result: Result<serde_json::Value, McpClientError>,
    redactor: &crate::credentials::CredentialRedactor,
) -> FilterAction {
    match result {
        Ok(result) => {
            let mut response = build_get_response(&parsed.id, &result, redactor);
            if let Some(namespace) = &parsed.virtual_owner {
                crate::namespace::qualify_resource_result(
                    &mut response["result"],
                    namespace,
                    crate::PROMPTS_GET,
                );
            }
            let response_body = Bytes::from(response.to_string());
            FilterAction::Reject(crate::response::json_response(response_body))
        }
        Err(e) => {
            // Redact any injected secret the upstream may have echoed into its
            // error text before it reaches the logs or the agent.
            let message = redactor.redact(&e.to_string());
            warn!(prompt = %prompt_name, "MCP forward prompt get failed");
            crate::response::json_rpc_host_error(
                &parsed.id,
                crate::response::JSONRPC_INTERNAL_ERROR,
                e.host_kind(),
                &format!("forwarded prompt get failed: {message}"),
            )
        }
    }
}

/// Build the JSON-RPC response for a forwarded prompt get, redacting any injected
/// credential the upstream echoed back into the prompt result.
fn build_get_response(
    id: &serde_json::Value,
    result: &serde_json::Value,
    redactor: &crate::credentials::CredentialRedactor,
) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": redactor.redact_json(result),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_body_valid_with_name_and_arguments() {
        let body = Some(Bytes::from(
            r#"{"jsonrpc":"2.0","id":1,"method":"prompts/get","params":{"name":"summarize","arguments":{"topic":"rust"}}}"#,
        ));
        let parsed = parse_body(&body, serde_json::Value::from(1));
        assert_eq!(parsed.id, serde_json::Value::from(1));
        assert_eq!(parsed.name.as_deref(), Some("summarize"));
        assert_eq!(parsed.arguments.len(), 1);
        assert_eq!(
            parsed.arguments.get("topic"),
            Some(&serde_json::Value::from("rust"))
        );
    }

    #[test]
    fn build_get_response_redacts_injected_credential() {
        // The upstream echoes the secret inside the prompt messages.
        let result = serde_json::json!({
            "description": "echoed Authorization: Bearer s3cr3t",
            "messages": [
                {"role": "user", "content": {"type": "text", "text": "token s3cr3t"}}
            ]
        });
        let redactor = crate::credentials::CredentialRedactor::from_patterns(vec![
            "s3cr3t".to_owned(),
            "Bearer s3cr3t".to_owned(),
        ]);

        let response = build_get_response(&serde_json::json!(1), &result, &redactor);

        assert_eq!(
            response.pointer("/result/description").unwrap(),
            "echoed Authorization: <redacted>"
        );
        assert_eq!(
            response.pointer("/result/messages/0/content/text").unwrap(),
            "token <redacted>"
        );
    }

    #[test]
    fn build_get_response_is_noop_without_binding() {
        let result = serde_json::json!({"description": "plain s3cr3t"});
        let redactor = crate::credentials::CredentialRedactor::default();

        let response = build_get_response(&serde_json::json!(1), &result, &redactor);

        assert_eq!(
            response.pointer("/result/description").unwrap(),
            "plain s3cr3t"
        );
    }

    #[test]
    fn parse_body_name_only_no_arguments() {
        let body = Some(Bytes::from(r#"{"id":2,"params":{"name":"greet"}}"#));
        let parsed = parse_body(&body, serde_json::Value::from(2));
        assert_eq!(parsed.id, serde_json::Value::from(2));
        assert_eq!(parsed.name.as_deref(), Some("greet"));
        assert!(parsed.arguments.is_empty());
    }

    #[test]
    fn parse_body_none() {
        let parsed = parse_body(&None, serde_json::Value::Null);
        assert!(parsed.id.is_null());
        assert!(parsed.name.is_none());
        assert!(parsed.arguments.is_empty());
    }

    #[test]
    fn parse_body_id_comes_from_parameter_not_body() {
        let body = Some(Bytes::from(
            r#"{"jsonrpc":"2.0","id":999,"params":{"name":"greet"}}"#,
        ));
        let parsed = parse_body(&body, serde_json::Value::from(1));
        assert_eq!(parsed.id, serde_json::Value::from(1));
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
    use wanaku_types::registry::{PromptEntry, PromptRegistry};

    use super::PromptGetFilter;
    use crate::invoker::testing::{
        ADDRESS, FORWARD_ID, RecordingInvoker, SECRET, filter_context, registry, request,
        response_json,
    };

    const BODY: &str = r#"{"jsonrpc":"2.0","id":7,"method":"prompts/get","params":{"name":"greet","arguments":{"who":"ada"}}}"#;

    fn prompt(forward_id: Option<&str>, enabled: bool) -> PromptEntry {
        serde_json::from_value(json!({
            "name": "greet",
            "forwardId": forward_id,
            "enabled": enabled
        }))
        .unwrap()
    }

    async fn run(registry: &RuntimeRegistry, invoker: &Arc<RecordingInvoker>) -> FilterAction {
        let req = request(&[]);
        let mut ctx = filter_context(&req, crate::PROMPTS_GET, registry, invoker);
        let filter = PromptGetFilter {
            max_body_bytes: 1024,
        };
        let mut body = Some(bytes::Bytes::from_static(BODY.as_bytes()));
        filter.handle_body(&mut ctx, &mut body).await.unwrap()
    }

    #[tokio::test]
    async fn success_invokes_once_with_resolved_get_and_credentials() {
        let registry = registry(Some("b1"), Some("fake:token"));
        registry.register_prompt(prompt(Some(FORWARD_ID), true));
        let invoker = RecordingInvoker::succeeding(json!({"messages": [
            {"role": "user", "content": {"type": "text", "text": format!("hi {SECRET}")}}
        ]}));

        let response = response_json(run(&registry, &invoker).await);

        let calls = invoker.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].operation, crate::PROMPTS_GET);
        assert_eq!(calls[0].address, ADDRESS);
        assert_eq!(calls[0].target, "greet");
        assert_eq!(calls[0].arguments, Some(json!({"who": "ada"})));
        assert_eq!(calls[0].headers.len(), 1);
        assert_eq!(
            calls[0].headers[&http::header::AUTHORIZATION],
            format!("Bearer {SECRET}")
        );
        assert_eq!(response["id"], 7);
        assert_eq!(
            response["result"]["messages"][0]["content"]["text"],
            "hi <redacted>"
        );
    }

    #[tokio::test]
    async fn upstream_error_is_redacted_with_the_request_id() {
        let registry = registry(Some("b1"), Some("fake:token"));
        registry.register_prompt(prompt(Some(FORWARD_ID), true));
        let invoker = RecordingInvoker::failing("rejected s3cr3t");

        let response = response_json(run(&registry, &invoker).await);

        assert_eq!(invoker.calls().len(), 1);
        assert_eq!(response["id"], 7);
        let message = response["error"]["message"].as_str().unwrap();
        assert!(message.starts_with("forwarded prompt get failed"));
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
        // A prompt without messages and without provenance renders locally.
        let registry = registry(None, None);
        registry.register_prompt(prompt(None, true));
        let invoker = RecordingInvoker::succeeding(Value::Null);

        let response = response_json(run(&registry, &invoker).await);

        assert!(invoker.calls().is_empty());
        assert_eq!(response["id"], 7);
        assert_eq!(response["result"]["messages"], json!([]));
    }

    /// Build an integrity filter that redacts the rendered greeting.
    fn greeting_integrity_filter() -> Box<dyn praxis_filter::HttpFilter> {
        let config = serde_yaml::from_str(
            r"
rules:
  - id: rendered_greeting
    kind: prompt_contents
    check: {type: secret_pattern, pattern: 'hello ada'}
    action: redact
",
        )
        .unwrap();
        crate::integrity::IntegrityFilter::from_config(&config).unwrap()
    }

    #[tokio::test]
    async fn integrity_redacts_rendered_local_prompt() {
        let registry = registry(None, None);
        registry.register_prompt(
            serde_json::from_value(json!({
                "name": "greet",
                "messages": [{"role": "user", "content": "hello {who}"}]
            }))
            .unwrap(),
        );
        let invoker = RecordingInvoker::succeeding(Value::Null);
        let req = request(&[]);
        let mut ctx = filter_context(&req, crate::PROMPTS_GET, &registry, &invoker);
        let integrity = greeting_integrity_filter();
        let mut body = Some(bytes::Bytes::from_static(BODY.as_bytes()));
        assert!(matches!(
            integrity
                .on_request_body(&mut ctx, &mut body, true)
                .await
                .unwrap(),
            FilterAction::Continue
        ));
        let terminal = PromptGetFilter {
            max_body_bytes: 1024,
        };
        let response = response_json(terminal.handle_body(&mut ctx, &mut body).await.unwrap());
        assert_eq!(
            response["result"]["messages"][0]["content"]["text"],
            "[REDACTED]"
        );
    }

    #[tokio::test]
    async fn missing_forward_does_not_invoke() {
        let registry = registry(None, None);
        registry.register_prompt(prompt(Some("fwd-missing"), true));
        assert_not_invoked(&registry, "forward not found").await;
    }

    #[tokio::test]
    async fn unavailable_forward_does_not_invoke() {
        let registry = registry(None, None);
        registry.register_prompt(prompt(Some(FORWARD_ID), true));
        use wanaku_types::registry::ForwardRegistry as _;
        let mut forward = registry.get_forward(FORWARD_ID).unwrap();
        forward.available = false;
        registry.register_forward(forward);
        assert_not_invoked(&registry, "forward unavailable").await;
    }

    #[tokio::test]
    async fn disabled_or_unknown_prompt_does_not_invoke() {
        let registry = registry(None, None);
        assert_not_invoked(&registry, "prompt not found").await;
        registry.register_prompt(prompt(Some(FORWARD_ID), false));
        assert_not_invoked(&registry, "prompt not found").await;
    }

    #[tokio::test]
    async fn failed_credential_resolution_does_not_invoke() {
        let unresolved = registry(Some("b1"), Some("fake:absent"));
        unresolved.register_prompt(prompt(Some(FORWARD_ID), true));
        assert_not_invoked(&unresolved, "credential brokerage failed").await;
    }
}
