use super::{Bytes, EvaluatorFilter, EvaluatorState, make_filter_context, request};
use serde_json::{Value, json};
use std::sync::Arc;
use wanaku_infra::registry::RuntimeRegistry;
use wanaku_types::correlation::REQUEST_ID_ARG;
use wanaku_types::feature::{Feature, HttpContext};
use wanaku_types::interactions::{InMemoryInteractionStore, Interaction, InteractionOwner};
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

#[test]
fn virtual_catalog_resolves_only_qualified_members() {
    use crate::scope::AuthorizedScope;

    let registry = catalog();
    for entry in [
        json!({"name": "tenant-a"}),
        json!({"name": "tenant-b"}),
        json!({"name": "allowed", "members": ["tenant-a"]}),
    ] {
        registry
            .try_register_namespace(serde_json::from_value(entry).unwrap())
            .unwrap();
    }
    let scope = AuthorizedScope::new(Some("virtual-ns/allowed"), Some(&[1]));
    let tools = scope.tools(&registry);
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "tenant-a/shared-name");
    let tool = scope.tool(&registry, "tenant-a/shared-name").unwrap();
    assert_eq!(tool.name, "tenant-a/shared-name");
    assert_eq!(tool.description, "authorized tool description");
    assert!(scope.tool(&registry, "shared-name").is_none());
    assert!(scope.tool(&registry, "tenant-b/shared-name").is_none());
    assert!(scope.history(&conversations(), "own").is_empty());
}

fn conversations() -> InMemoryInteractionStore {
    let interactions = InMemoryInteractionStore::new(10);
    for (namespace, principal, id, content) in [
        ("tenant-a", &[1][..], "own", "authorized conversation text"),
        ("tenant-a", &[2][..], "own", "foreign principal text"),
        ("tenant-b", &[1][..], "own", "foreign namespace text"),
        ("tenant-b", &[2][..], "foreign", "foreign conversation text"),
        ("tenant-a", &[][..], "own", "legacy conversation text"),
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

#[expect(
    clippy::too_many_lines,
    reason = "Sets up the LLM evaluator and attempts the obsolete namespace binding"
)]
async fn llm_evaluator() -> (MockServer, EvaluatorState) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"message": {"content": "[]"}}]
        })))
        .mount(&server)
        .await;
    let feature = crate::EvaluatorFeature::new();
    let headers = http::HeaderMap::new();
    let obsolete_binding = HttpContext::new(
        "PUT",
        "/api/v1/evaluators/namespaces/tenant-a",
        None,
        Some(r#"{"conversation_id":"foreign"}"#),
        &headers,
    );
    assert!(feature.handle_route(&obsolete_binding).await.is_none());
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

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "Runs distinct authorization cases and checks captured LLM request bodies"
)]
async fn evaluator_sends_only_authorized_context_to_llm() {
    let (server, state) = llm_evaluator().await;
    let registry = catalog();
    let interactions = conversations();
    let mut request = request();
    request.uri = "/tenant-a/mcp".parse().unwrap();
    let cases = [
        (Some("tenant-a"), Some("own"), true, true),
        (Some("tenant-a"), Some("foreign"), true, false),
        (Some("tenant-a"), None, true, false),
        (Some("tenant-a"), Some("own"), false, false),
        (None, Some("own"), true, false),
    ];

    for (namespace, id, authenticated, _) in cases {
        let mut ctx = make_filter_context(&request);
        ctx.set_metadata(wanaku_filters::MCP_METHOD_KEY, wanaku_types::TOOLS_LIST);
        if let Some(namespace) = namespace {
            ctx.set_metadata(wanaku_types::NAMESPACE_METADATA_KEY, namespace);
        }
        ctx.downstream_tls = authenticated;
        ctx.peer_identity = authenticated.then(|| {
            Arc::new(praxis_filter::TlsPeerIdentity {
                cert_digest: vec![1],
                organization: None,
                serial_number: None,
            })
        });
        ctx.extensions.insert(state.clone());
        ctx.extensions.insert(registry.clone());
        ctx.extensions.insert(interactions.clone());
        let arguments = id.map_or_else(|| json!({}), |id| json!({(REQUEST_ID_ARG): id}));
        let mut body = Some(Bytes::from(
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/list",
                "params": {"arguments": arguments}
            })
            .to_string(),
        ));
        let action = EvaluatorFilter {
            max_body_bytes: 1024,
        }
        .handle_body(&mut ctx, &mut body)
        .await
        .unwrap();
        assert!(matches!(action, praxis_filter::FilterAction::Continue));
    }

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), cases.len());
    for (request, (namespace, _, _, has_history)) in requests.iter().zip(cases) {
        let payload: Value = serde_json::from_slice(&request.body).unwrap();
        let prompt = payload["messages"][1]["content"].as_str().unwrap();
        assert_eq!(
            prompt.contains("shared-name: authorized tool description"),
            namespace.is_some()
        );
        assert_eq!(prompt.contains("authorized conversation text"), has_history);
        assert_eq!(prompt.contains("## Conversation Context"), has_history);
        for marker in [
            "foreign duplicate description",
            "foreign tool description",
            "foreign principal text",
            "foreign namespace text",
            "foreign conversation text",
            "legacy conversation text",
        ] {
            assert!(!prompt.contains(marker), "LLM prompt exposed {marker}");
        }
    }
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
                scope: AuthorizedScope::new(Some("tenant-a"), Some(&[1])),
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
