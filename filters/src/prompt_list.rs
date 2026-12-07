use bytes::Bytes;
use praxis_filter::{FilterAction, FilterError, HttpFilterContext};
use tracing::trace;
use wanaku_infra::registry::RuntimeRegistry;
use wanaku_types::registry::{PromptEntry, PromptRegistry};

crate::body_filter_boilerplate!(PromptListFilter, "wanaku_prompt_list");

impl PromptListFilter {
    async fn handle_body(
        &self,
        ctx: &mut HttpFilterContext<'_>,
        _body: &mut Option<Bytes>,
    ) -> Result<FilterAction, FilterError> {
        if ctx.get_metadata(crate::MCP_METHOD_KEY) != Some(crate::PROMPTS_LIST) {
            return Ok(FilterAction::Continue);
        }

        let namespace = ctx
            .get_metadata(crate::namespace::NAMESPACE_METADATA_KEY)
            .unwrap_or(wanaku_types::registry::DEFAULT_NAMESPACE);

        trace!(namespace = %namespace, "handling MCP prompts/list request");

        let json_rpc_id =
            crate::response::json_rpc_id_from_metadata(ctx.get_metadata(crate::MCP_ID_KEY));

        let Some(registry) = ctx.extensions.get::<RuntimeRegistry>() else {
            tracing::error!("RuntimeRegistry not found in request extensions");
            return Ok(crate::response::json_rpc_error(
                &json_rpc_id,
                crate::response::JSONRPC_INTERNAL_ERROR,
                "internal error: registry unavailable",
            ));
        };

        Ok(prompt_list_response(
            registry,
            namespace,
            ctx.extensions.get::<crate::NamespaceAuthorization>(),
            &json_rpc_id,
        ))
    }
}

fn prompt_list_response(
    registry: &RuntimeRegistry,
    namespace: &str,
    authorization: Option<&crate::NamespaceAuthorization>,
    json_rpc_id: &serde_json::Value,
) -> FilterAction {
    let mut prompts = registry.list_prompts_in_namespace(namespace);
    prompts.retain(|prompt| {
        crate::namespace_authorization::catalog_entry_allowed(
            authorization,
            namespace,
            prompt.namespace.as_deref(),
        )
    });
    let mcp_prompts: Vec<serde_json::Value> = prompts.iter().map(prompt_definition).collect();

    let response = serde_json::json!({
        "jsonrpc": "2.0",
        "id": json_rpc_id,
        "result": {
            "prompts": mcp_prompts,
        }
    });

    let response_body = Bytes::from(response.to_string());
    FilterAction::Reject(crate::response::json_response(response_body))
}

fn prompt_definition(prompt: &PromptEntry) -> serde_json::Value {
    let args: Vec<serde_json::Value> = prompt
        .arguments
        .iter()
        .map(|argument| {
            serde_json::json!({
                "name": argument.name,
                "description": argument.description,
                "required": argument.required,
            })
        })
        .collect();

    serde_json::json!({
        "name": prompt.name,
        "description": prompt.description,
        "arguments": args,
    })
}
