use bytes::Bytes;
use praxis_filter::{FilterAction, FilterError, HttpFilterContext};
use wanaku_infra::registry::RuntimeRegistry;
use wanaku_types::registry::ToolRegistry;

crate::body_filter_boilerplate!(ToolListFilter, "wanaku_tool_list");

impl ToolListFilter {
    async fn handle_body(
        &self,
        ctx: &mut HttpFilterContext<'_>,
        _body: &mut Option<Bytes>,
    ) -> Result<FilterAction, FilterError> {
        if ctx.get_metadata(crate::MCP_METHOD_KEY) != Some(crate::TOOLS_LIST) {
            return Ok(FilterAction::Continue);
        }

        let namespace = ctx
            .get_metadata(crate::namespace::NAMESPACE_METADATA_KEY)
            .unwrap_or(wanaku_types::registry::DEFAULT_NAMESPACE);

        tracing::debug!(namespace = %namespace, "handling MCP tools/list request");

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

        Ok(tool_list_response(
            registry,
            namespace,
            ctx.extensions.get::<crate::NamespaceAuthorization>(),
            &json_rpc_id,
        ))
    }
}

fn tool_list_response(
    registry: &RuntimeRegistry,
    namespace: &str,
    authorization: Option<&crate::NamespaceAuthorization>,
    json_rpc_id: &serde_json::Value,
) -> FilterAction {
    let mut tools = registry.list_tools_in_namespace(namespace);
    tools.retain(|tool| {
        crate::namespace_authorization::catalog_entry_allowed(
            authorization,
            namespace,
            tool.namespace.as_deref(),
        )
    });

    tracing::debug!(namespace = %namespace, tool_count = tools.len(), "tools found in namespace");
    let mcp_tools: Vec<serde_json::Value> = tools
        .iter()
        .map(wanaku_types::registry::ToolEntry::mcp_definition)
        .collect();

    let response = serde_json::json!({
        "jsonrpc": "2.0",
        "id": json_rpc_id,
        "result": {
            "tools": mcp_tools,
        }
    });

    let response_body = Bytes::from(response.to_string());
    FilterAction::Reject(crate::response::json_response(response_body))
}
