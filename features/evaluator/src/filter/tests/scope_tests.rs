use super::{Bytes, EvaluatorFilter, EvaluatorState, make_filter_context, request};
use praxis_filter::{FilterAction, FilterEntry, FilterPipeline, HttpFilterContext};
use serde_json::{Value, json};
use wanaku_feature_intercept::filter::InterceptFilter;
use wanaku_filters::{McpIdFilter, NamespaceAuthorizationFilter, NamespaceFilter};
use wanaku_infra::registry::RuntimeRegistry;
use wanaku_types::authorization::ExternalAuthorization;
use wanaku_types::correlation::REQUEST_ID_ARG;
use wanaku_types::feature::{Feature, HttpContext};
use wanaku_types::interactions::{
    InMemoryInteractionStore, Interaction, InteractionOwner, InteractionStore,
};
use wanaku_types::registry::ToolRegistry;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

fn catalog() -> RuntimeRegistry {
    let registry = RuntimeRegistry::new();
    for (namespace, name, description) in [
        ("tenant-a", "shared-name", "authorized tool description"),
        ("tenant-b", "shared-name", "foreign duplicate description"),
        ("tenant-b", "foreign-tool", "foreign tool description"),
    ] {
        registry.register_tool(
            serde_json::from_value(json!({
                "namespace": namespace, "name": name, "description": description,
                "uri": "test", "type": "mcp-forward", "inputSchema": {}
            }))
            .unwrap(),
        );
    }
    registry
}

#[tokio::test]
async fn virtual_catalog_resolves_only_qualified_members() {
    use crate::scope::AuthorizedScope;

    let registry = catalog();
    for entry in [
        json!({"name": "tenant-a"}),
        json!({"name": "tenant-b"}),
        json!({"name": "allowed", "members": ["tenant-a"]}),
    ] {
        register_namespace(&registry, entry);
    }
    let pipeline = mcp_pipeline(true);
    let request = mcp_request("/virtual-ns/allowed/mcp");
    let mut ctx = make_filter_context(&request);
    set_authorization(&mut ctx, "alice", ["virtual-ns/allowed", "tenant-a"]);
    ctx.extensions.insert(registry.clone());
    assert_route_continues(&pipeline, &mut ctx, None).await;
    let scope = AuthorizedScope::from_request(&ctx);
    assert_only_qualified_member(&scope, &registry);
    assert!(scope.history(&conversations(), "own").is_empty());

    // A registry update after authorization cannot expose an ungranted member.
    register_namespace(
        &registry,
        json!({"name": "allowed", "members": ["tenant-a", "tenant-b"]}),
    );
    assert!(scope.tool(&registry, "tenant-b/shared-name").is_none());
    assert_eq!(scope.tools(&registry).len(), 1);
    let tools = listed_tools(&mut ctx).await;
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "tenant-a/shared-name");
}

fn register_namespace(registry: &RuntimeRegistry, entry: Value) {
    registry
        .try_register_namespace(serde_json::from_value(entry).unwrap())
        .unwrap();
}

/// The scope shows only the qualified `tenant-a` tool.
fn assert_only_qualified_member(scope: &crate::scope::AuthorizedScope, registry: &RuntimeRegistry) {
    let tools = scope.tools(registry);
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "tenant-a/shared-name");
    let tool = scope.tool(registry, "tenant-a/shared-name").unwrap();
    assert_eq!(tool.name, "tenant-a/shared-name");
    assert_eq!(tool.description, "authorized tool description");
    assert!(scope.tool(registry, "shared-name").is_none());
    assert!(scope.tool(registry, "tenant-b/shared-name").is_none());
}

/// The tools that the ordinary `tools/list` filter returns.
async fn listed_tools(ctx: &mut HttpFilterContext<'_>) -> Vec<Value> {
    let list = wanaku_filters::ToolListFilter::from_config(&serde_yaml::Value::Null).unwrap();
    let FilterAction::Reject(response) = list.on_request_body(ctx, &mut None, true).await.unwrap()
    else {
        unreachable!("expected the ordinary tools/list response");
    };
    let response: Value = serde_json::from_slice(&response.body.unwrap()).unwrap();
    response["result"]["tools"].as_array().unwrap().clone()
}

fn conversations() -> InMemoryInteractionStore {
    let interactions = InMemoryInteractionStore::new(10);
    for (namespace, principal, id, content) in [
        ("tenant-a", "alice", "own", "authorized conversation text"),
        ("tenant-a", "bob", "own", "foreign principal text"),
        ("tenant-b", "alice", "own", "foreign namespace text"),
        ("tenant-b", "bob", "foreign", "foreign conversation text"),
        ("tenant-a", "", "own", "legacy conversation text"),
    ] {
        interactions.record_scoped(
            Interaction {
                conversation_id: Some(id.to_owned()),
                epoch_ms: 0,
                path: "/v1/chat/completions".to_owned(),
                completion_id: None,
                model: None,
                request_body: json!({"messages": [{"role": "user", "content": content}]}),
                response_body: Value::Null,
                status_code: 200,
                duration_ms: 0,
            },
            InteractionOwner::new(namespace, principal),
        );
    }
    interactions
}

/// An LLM server that keeps no tool in every filter response.
async fn empty_filter_server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"message": {"content": "[]"}}]
        })))
        .mount(&server)
        .await;
    server
}

async fn llm_evaluator() -> (MockServer, EvaluatorState) {
    let server = empty_filter_server().await;
    let feature = crate::EvaluatorFeature::new();
    assert_obsolete_binding_is_not_routed(&feature).await;
    let state = feature.state();
    state
        .load_llm_connections(vec![crate::config::LlmConnection {
            name: "remote".into(),
            url: server.uri(),
            model: "test".into(),
            api_key: "test".into(),
        }])
        .unwrap();
    let processor =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pass.wat");
    state.load_evaluators(vec![
        serde_json::from_value(json!({
            "name": "catalog",
            "trigger": {"method": "tools/list"},
            "engine": {"type": "llm", "connection": "remote", "operation": "filter", "prompt": "Filter the catalog."},
            "processor": {"path": processor}
        }))
        .unwrap(),
    ]);
    (server, state)
}

/// The feature no longer owns the namespace conversation binding route.
async fn assert_obsolete_binding_is_not_routed(feature: &crate::EvaluatorFeature) {
    let headers = http::HeaderMap::new();
    let obsolete_binding = HttpContext::new(
        "PUT",
        "/api/v1/evaluators/namespaces/tenant-a",
        None,
        Some(r#"{"conversation_id":"foreign"}"#),
        &headers,
    );
    assert!(feature.handle_route(&obsolete_binding).await.is_none());
}

praxis_filter::register_filters!(
    http "mcp" => praxis_ai_filters::McpFilter::from_config,
    http "wanaku_mcp_id" => McpIdFilter::from_config,
    http "wanaku_namespace" => NamespaceFilter::from_config,
    http "wanaku_namespace_authorization" => NamespaceAuthorizationFilter::from_config,
    http "wanaku_evaluator" => EvaluatorFilter::from_config,
    http "wanaku_intercept" => InterceptFilter::from_config
);

fn build_pipeline(filters: &str) -> FilterPipeline {
    let registry = custom_registry();
    let mut entries: Vec<FilterEntry> = serde_yaml::from_str(filters).unwrap();
    FilterPipeline::build(&mut entries, &registry).unwrap()
}

fn mcp_pipeline(authorize: bool) -> FilterPipeline {
    let auth = if authorize {
        "- filter: wanaku_namespace_authorization\n"
    } else {
        ""
    };
    build_pipeline(&format!(
        "- filter: mcp\n- filter: wanaku_mcp_id\n- filter: wanaku_namespace\n{auth}- filter: wanaku_evaluator"
    ))
}

fn mcp_request(path: &str) -> praxis_filter::Request {
    let mut request = request();
    request.uri = path.parse().unwrap();
    request.headers.insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/json"),
    );
    request
}

fn set_authorization<const N: usize>(
    ctx: &mut HttpFilterContext<'_>,
    principal: &str,
    namespaces: [&str; N],
) {
    let authorization =
        ExternalAuthorization::new(principal, namespaces.map(str::to_owned)).unwrap();
    ctx.extensions.insert(authorization);
}

async fn list_tools(
    pipeline: &FilterPipeline,
    ctx: &mut HttpFilterContext<'_>,
    id: Option<&str>,
) -> FilterAction {
    let arguments = id.map_or_else(|| json!({}), |id| json!({(REQUEST_ID_ARG): id}));
    let mut body = Some(Bytes::from(
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/list",
            "params": {"arguments": arguments}
        })
        .to_string(),
    ));
    Box::pin(pipeline.execute_http_request_body(ctx, &mut body, true))
        .await
        .unwrap()
}

async fn assert_route_continues(
    pipeline: &FilterPipeline,
    ctx: &mut HttpFilterContext<'_>,
    id: Option<&str>,
) {
    let action = list_tools(pipeline, ctx, id).await;
    assert!(!matches!(action, FilterAction::Reject(_)));
}

async fn capture(
    store: &InMemoryInteractionStore,
    namespace: &str,
    granted_namespace: &str,
    text: &str,
) -> String {
    let pipeline = build_pipeline(&format!(
        "- filter: wanaku_intercept\n  conversation_namespace: {namespace}"
    ));
    let request = mcp_request("/v1/chat/completions");
    let mut ctx = make_filter_context(&request);
    set_authorization(&mut ctx, "alice", [granted_namespace]);
    ctx.extensions.insert(store.clone());
    let mut body = Some(Bytes::from(
        json!({"messages": [{"role": "user", "content": text}]}).to_string(),
    ));
    let request_action = Box::pin(pipeline.execute_http_request_body(&mut ctx, &mut body, true))
        .await
        .unwrap();
    assert!(matches!(request_action, FilterAction::Continue));
    let mut response = Some(Bytes::from_static(
        br#"{"id":"model-response","choices":[]}"#,
    ));
    let response_action = pipeline
        .execute_http_response_body(&mut ctx, &mut response, true)
        .unwrap();
    assert!(matches!(response_action, FilterAction::Continue));
    store
        .list()
        .last()
        .unwrap()
        .conversation_id
        .clone()
        .unwrap()
}

fn assert_prompt(request: &wiremock::Request, has_catalog: bool, has_history: bool) {
    let payload: Value = serde_json::from_slice(&request.body).unwrap();
    let prompt = payload["messages"][1]["content"].as_str().unwrap();
    assert_eq!(
        prompt.contains("shared-name: authorized tool description"),
        has_catalog
    );
    assert_eq!(prompt.contains("authorized conversation text"), has_history);
    assert_eq!(prompt.contains("## Conversation Context"), has_history);
    for marker in [
        "foreign duplicate description",
        "foreign tool description",
        "foreign namespace text",
        "ungranted capture text",
    ] {
        assert!(!prompt.contains(marker), "LLM prompt exposed {marker}");
    }
}

#[tokio::test]
async fn namespace_authorization_stops_a_foreign_route_before_evaluation() {
    let (server, state) = llm_evaluator().await;
    let pipeline = mcp_pipeline(true);
    let mut request = mcp_request("/tenant-b/mcp");
    request.headers.insert(
        "x-authenticated-principal",
        http::HeaderValue::from_static("alice"),
    );
    request.headers.insert(
        "x-authorized-namespaces",
        http::HeaderValue::from_static("tenant-b"),
    );

    for has_authorization in [false, true] {
        let mut ctx = make_filter_context(&request);
        if has_authorization {
            set_authorization(&mut ctx, "alice", ["tenant-a"]);
        }
        ctx.extensions.insert(catalog());
        ctx.extensions.insert(state.clone());
        ctx.extensions.insert(InMemoryInteractionStore::new(10));
        let FilterAction::Reject(response) = list_tools(&pipeline, &mut ctx, None).await else {
            unreachable!("principal without a grant reached the routed namespace");
        };
        let response: Value = serde_json::from_slice(&response.body.unwrap()).unwrap();
        assert_eq!(response["error"]["code"], -32001);
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn evaluator_only_receives_history_captured_for_its_scope() {
    let (server, state) = llm_evaluator().await;
    let registry = catalog();
    let store = InMemoryInteractionStore::new(10);
    let [owned, foreign, unowned] = scoped_captures(&store).await;
    let authorized = mcp_pipeline(true);
    let unresolved = mcp_pipeline(false);
    let request = mcp_request("/tenant-a/mcp");
    let cases = [
        (&authorized, Some("alice"), &owned, true, true),
        (&authorized, Some("bob"), &owned, true, false),
        (&authorized, Some("alice"), &foreign, true, false),
        (&authorized, Some("alice"), &unowned, true, false),
        (&unresolved, None, &owned, false, false),
        (&unresolved, Some("alice"), &owned, false, false),
    ];

    for (pipeline, principal, id, _, _) in cases {
        let mut ctx = make_filter_context(&request);
        if let Some(principal) = principal {
            set_authorization(&mut ctx, principal, ["tenant-a"]);
        }
        ctx.extensions.insert(registry.clone());
        ctx.extensions.insert(state.clone());
        ctx.extensions.insert(store.clone());
        assert_route_continues(pipeline, &mut ctx, Some(id)).await;
    }

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), cases.len());
    for (request, (_, _, _, has_catalog, has_history)) in requests.iter().zip(cases) {
        assert_prompt(request, has_catalog, has_history);
    }
}

/// Conversations captured in the granted namespace, in a foreign namespace,
/// and in a namespace that the capture principal was not granted.
async fn scoped_captures(store: &InMemoryInteractionStore) -> [String; 3] {
    [
        capture(
            store,
            "tenant-a",
            "tenant-a",
            "authorized conversation text",
        )
        .await,
        capture(store, "tenant-b", "tenant-b", "foreign namespace text").await,
        capture(store, "tenant-a", "tenant-b", "ungranted capture text").await,
    ]
}

#[test]
fn wasm_processor_reads_only_authorized_context() {
    use crate::engine::{CompiledEvaluator, ExecutionContext, ExecutionMode};
    use crate::scope::AuthorizedScope;

    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/scoped-reads.wat");
    let processor = CompiledEvaluator::from_file("scoped-reads", &fixture).unwrap();
    let result = processor
        .evaluate(
            ExecutionContext {
                scope: AuthorizedScope::new(Some("tenant-a"), Some("alice")),
                copy_grant: None,
                registry: catalog(),
                interactions: conversations(),
                compiled_schema: None,
                allow_side_effects: false,
                mode: ExecutionMode::Production,
                limits: None,
            },
            crate::wit_types::EvaluationContext {
                method: "tools/list".to_owned(),
                namespace: "tenant-a".to_owned(),
                tool_name: None,
                arguments: vec![],
                llm_result: String::new(),
                conversation_id: None,
            },
        )
        .unwrap();
    assert!(matches!(result.action, crate::action::ActionResult::Pass));
}
