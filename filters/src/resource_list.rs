use bytes::Bytes;
use praxis_filter::{FilterAction, FilterError, HttpFilterContext};
use tracing::trace;
use wanaku_infra::registry::RuntimeRegistry;
use wanaku_types::registry::{ResourceEntry, ResourceRegistry};

crate::body_filter_boilerplate!(ResourceListFilter, "wanaku_resource_list");

impl ResourceListFilter {
    async fn handle_body(
        &self,
        ctx: &mut HttpFilterContext<'_>,
        _body: &mut Option<Bytes>,
    ) -> Result<FilterAction, FilterError> {
        let is_template_list = match ctx.get_metadata(crate::MCP_METHOD_KEY) {
            Some(crate::RESOURCES_LIST) => false,
            Some(crate::RESOURCES_TEMPLATES_LIST) => true,
            _ => return Ok(FilterAction::Continue),
        };

        let namespace = ctx
            .get_metadata(crate::namespace::NAMESPACE_METADATA_KEY)
            .unwrap_or(wanaku_types::registry::DEFAULT_NAMESPACE);

        trace!(namespace = %namespace, "handling MCP resources/list request");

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

        Ok(resource_list_response(
            registry,
            namespace,
            ctx.extensions.get::<crate::NamespaceAuthorization>(),
            &json_rpc_id,
            is_template_list,
        ))
    }
}

fn resource_list_response(
    registry: &RuntimeRegistry,
    namespace: &str,
    authorization: Option<&crate::NamespaceAuthorization>,
    json_rpc_id: &serde_json::Value,
    is_template_list: bool,
) -> FilterAction {
    let (result_key, uri_key) = if is_template_list {
        ("resourceTemplates", "uriTemplate")
    } else {
        ("resources", "uri")
    };
    let entries: Vec<serde_json::Value> = registry
        .list_resources_in_namespace(namespace)
        .iter()
        .filter(|resource| {
            crate::namespace_authorization::catalog_entry_allowed(
                authorization,
                namespace,
                resource.namespace.as_deref(),
            ) && resource.is_template() == is_template_list
        })
        .map(|resource| resource_definition(resource, uri_key))
        .collect();
    let response = serde_json::json!({
        "jsonrpc": "2.0",
        "id": json_rpc_id,
        "result": { (result_key): entries }
    });

    let response_body = Bytes::from(response.to_string());
    FilterAction::Reject(crate::response::json_response(response_body))
}

fn resource_definition(resource: &ResourceEntry, uri_key: &str) -> serde_json::Value {
    serde_json::json!({
        (uri_key): resource.location,
        "name": resource.name,
        "description": resource.description,
        "mimeType": resource.mime_type,
    })
}
