//! Composition tests for the assembled application.
//!
//! The tests build the production runtime graph with [`App::build`], drive
//! the management API through [`WanakuManagementService::dispatch`], and run
//! MCP requests through the assembled `mcp` listener pipeline in process.
//! They bind no ports and contact no external services.
//!
//! [`WanakuManagementService::dispatch`]: wanaku_server::management::WanakuManagementService::dispatch
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

use std::sync::{Arc, Mutex};

use bytes::Bytes;
use opentelemetry::trace::{
    SpanContext, SpanId, TraceContextExt, TraceFlags, TraceId, TraceState, TracerProvider,
};
use opentelemetry_sdk::trace::{SdkTracerProvider, SpanData, SpanExporter};
use praxis_filter::FilterAction;
use praxis_protocol::http::pingora::context::PingoraRequestCtx;
use serde_json::{Value, json};
use tracing::{Instrument, instrument::WithSubscriber};
use tracing_opentelemetry::OpenTelemetrySpanExt;
use tracing_subscriber::{filter::LevelFilter, layer::SubscriberExt};

use wanaku_infra::credentials::CredentialBroker;
use wanaku_server::app::{App, AppPersistence, AppResources, AppSettings};
use wanaku_types::credentials::ResolverRegistry;
use wanaku_types::feature::HttpContext;
use wanaku_types::governance::GovernanceConfig;
use wanaku_types::persistence::{PersistenceBackend, PersistenceError, RegistrySnapshot};
use wanaku_types::registry::{
    ForwardRegistry, PromptRegistry, ResourceRegistry, ToolEntry, ToolRegistry,
};

const POLICY_DENIED: i64 = -32003;
const EVALUATOR_DENIED: i64 = -32001;

/// Build an application from the embedded pipeline configuration, with
/// in-memory persistence and a broker that has no secret resolvers.
fn build_app() -> App {
    assemble_app(None).expect("application assembles")
}

fn assemble_app(wanaku_config: Option<&serde_yaml::Value>) -> Result<App, String> {
    let pipeline = wanaku_server::load_config(None).expect("embedded pipeline configuration");
    build_with_pipeline(&pipeline, wanaku_config)
}

fn build_with_pipeline(
    pipeline: &praxis_core::config::Config,
    wanaku_config: Option<&serde_yaml::Value>,
) -> Result<App, String> {
    build_with_governance(pipeline, wanaku_config, GovernanceConfig::default())
}

fn build_with_governance(
    pipeline: &praxis_core::config::Config,
    wanaku_config: Option<&serde_yaml::Value>,
    governance: GovernanceConfig,
) -> Result<App, String> {
    App::build(
        &AppSettings {
            pipeline,
            wanaku_config,
            governance,
            identity: None,
            plugins_dir: None,
        },
        AppResources {
            persistence: AppPersistence::default(),
            broker: Arc::new(CredentialBroker::new(ResolverRegistry::new())),
        },
    )
}

const CONNECTOR_CONFIG: &str = r#"
connector_profiles:
  - identity: {name: partner, version: 1}
    provider_key: partner
    transport: mcp_streamable_http
    address: {require_tls: true}
    credentials:
      - purpose: discovery
        allowed_mechanisms: [{type: bearer}]
connector_instances:
  - profile: {name: partner, version: 1}
    name: connector-a
    namespace: default
    address: https://unused.example/mcp
    credential_bindings: {discovery: binding-a}
bindings:
  - id: binding-a
    forward_id: connector-a
    origin: https://unused.example
    mechanism: {type: bearer}
    secret_refs: ["env:PARTNER_TOKEN"]
    allowed_purposes: [discovery]
"#;

#[test]
fn embedding_filter_is_available_to_the_assembled_pipeline() {
    let mut pipeline = wanaku_server::load_config(None).unwrap();
    let router = pipeline
        .filter_chains
        .iter_mut()
        .find(|chain| chain.name == "mcp_router")
        .unwrap();
    router
        .filters
        .push(serde_yaml::from_str("filter: embedding_filter").unwrap());

    App::build_with_filters(
        &AppSettings {
            pipeline: &pipeline,
            wanaku_config: None,
            governance: GovernanceConfig::default(),
            identity: None,
            plugins_dir: None,
        },
        AppResources {
            persistence: AppPersistence::default(),
            broker: Arc::new(CredentialBroker::new(ResolverRegistry::new())),
        },
        |registry| {
            praxis_filter::register_filters!(
                @register registry,
                http "embedding_filter" => wanaku_filters::NamespaceFilter::from_config
            );
        },
    )
    .unwrap();
}

#[test]
fn startup_validates_connectors_with_brokerage_metadata_without_publishing() {
    let config = serde_yaml::from_str(CONNECTOR_CONFIG).unwrap();
    let app = assemble_app(Some(&config)).unwrap();
    let registry = &app.registry;
    assert!(registry.list_forwards().is_empty());
    assert_eq!(
        (
            registry.tool_count(),
            registry.resource_count(),
            registry.prompt_count()
        ),
        (0, 0, 0)
    );
}

#[test]
fn startup_rejects_connector_profile_violations_before_discovery() {
    let collision = format!(
        "{CONNECTOR_CONFIG}\nforwards: [{{name: connector-a, address: 'https://unused.example/mcp'}}]"
    );
    for (yaml, expected) in [
        (
            CONNECTOR_CONFIG.replace("https://unused.example/mcp", "http://unused.example/mcp"),
            "field \"address\"",
        ),
        (
            CONNECTOR_CONFIG.replace(
                "origin: https://unused.example",
                "origin: https://other.example",
            ),
            "binding is missing or incompatible",
        ),
        (
            CONNECTOR_CONFIG.replace(
                "profile: {name: partner, version: 1}",
                "profile: {name: partner, version: 2}",
            ),
            "unknown profile version",
        ),
        (collision, "already in use by a forward"),
    ] {
        let config = serde_yaml::from_str(&yaml).unwrap();
        let error = assemble_app(Some(&config)).err().unwrap();
        assert!(error.contains(expected), "{error}");
    }
}

/// The embedded pipeline with a 2 MiB MCP body limit and a blocking external
/// integrity scanner that cannot be reached.
fn external_scanner_pipeline() -> praxis_core::config::Config {
    let mut config = wanaku_server::load_config(None).expect("embedded pipeline configuration");
    let router = config
        .filter_chains
        .iter_mut()
        .find(|chain| chain.name == "mcp_router")
        .unwrap();
    for filter in &mut router.filters {
        match filter.filter_type.as_str() {
            "wanaku_mcp_id" => {
                filter.config = serde_yaml::from_str("max_body_bytes: 2097152").unwrap();
            }
            "wanaku_mcp_integrity" => {
                filter.config = serde_yaml::from_str(
                    "external: {id: test, url: 'https://scanner.invalid', kinds: [tool_arguments], action: block}",
                ).unwrap();
            }
            _ => {}
        }
    }
    config
}

fn assert_mcp_body_limit(app: &App, max_bytes: usize) {
    assert_eq!(
        app.pipelines
            .get("mcp")
            .expect("MCP listener pipeline")
            .load()
            .body_capabilities()
            .request_body_mode,
        praxis_filter::BodyMode::StreamBuffer {
            max_bytes: Some(max_bytes)
        }
    );
}

#[tokio::test]
async fn action_policy_denial_precedes_external_integrity_inspection() {
    let config = external_scanner_pipeline();
    let app = build_with_pipeline(&config, None).expect("application assembles");
    assert_mcp_body_limit(&app, 2_097_152);
    register_tool(&app, "weather");
    let call = json!({
        "jsonrpc":"2.0","id":7,"method":"tools/call",
        "params":{"name":"weather","arguments":{"payload":"x".repeat(1_048_576)}}
    });

    put_policy(&app, "deny-weather", "deny").await;
    assert_eq!(
        mcp(&app, &call).await.unwrap()["error"]["code"],
        POLICY_DENIED
    );
    assert!(
        audit_events(&app)
            .await
            .iter()
            .all(|event| event["reason_code"] != "mcp_content_integrity")
    );

    put_policy(&app, "allow-weather", "allow").await;
    assert_eq!(
        mcp(&app, &call).await.unwrap()["error"]["code"],
        POLICY_DENIED
    );
    assert!(audit_events(&app).await.iter().any(|event| {
        event["attributes"]["scanner_failure"]["reason"] == "scanner_request_size_limit"
    }));
}

fn register_tool(app: &App, name: &str) {
    let tool: ToolEntry = serde_json::from_value(json!({
        "name": name,
        "description": "test tool",
        "uri": name,
        "type": "mcp",
        "inputSchema": {"type": "object"},
        "forwardId": "absent-forward",
    }))
    .expect("valid tool entry");
    app.registry.register_tool(tool);
}

async fn manage(app: &App, method: &str, path: &str, body: Option<&str>) -> (u16, Value) {
    let headers = http::HeaderMap::new();
    let (path, query) = path
        .split_once('?')
        .map_or((path, None), |(path, query)| (path, Some(query)));
    let ctx = HttpContext::new(method, path, query, body, &headers);
    let response = app.management.dispatch(&ctx).await;
    let body = serde_json::from_slice(response.body()).expect("management JSON body");
    (response.status().as_u16(), body)
}

/// Run one MCP JSON-RPC request through the assembled `mcp` pipeline.
///
/// This mirrors the protocol layer for a `StreamBuffer` request: the
/// pipeline prepares the request extensions, then runs the body filters
/// with the complete body. Returns the synthetic JSON-RPC response that a
/// filter produced, or `None` when the request continues to an upstream.
async fn mcp(app: &App, request: &Value) -> Option<Value> {
    mcp_at(app, "/default/mcp", request).await
}

async fn mcp_at(app: &App, path: &str, request: &Value) -> Option<Value> {
    protocol_request(app, "mcp", http::Method::POST, path, request).await
}

async fn protocol_request(
    app: &App,
    listener: &str,
    method: http::Method,
    path: &str,
    request: &Value,
) -> Option<Value> {
    protocol_request_with_id(app, listener, method, (path, None), request).await
}

fn json_headers(request_id: Option<&str>) -> http::HeaderMap {
    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::CONTENT_TYPE,
        "application/json".parse().unwrap(),
    );
    if let Some(id) = request_id {
        headers.insert("x-request-id", id.parse().unwrap());
    }
    headers
}

async fn protocol_request_with_id(
    app: &App,
    listener: &str,
    method: http::Method,
    (path, request_id): (&str, Option<&str>),
    request: &Value,
) -> Option<Value> {
    let swap = app.pipelines.get(listener).expect("listener pipeline");
    let mut protocol = PingoraRequestCtx::default();
    let pipeline = protocol.pin_pipeline(swap);
    let http_request = praxis_filter::Request {
        method,
        uri: path.parse().expect("MCP path"),
        headers: json_headers(request_id),
    };
    let mut ctx = protocol.build_filter_context(&pipeline, &http_request, None);
    let mut body = Some(Bytes::from(request.to_string()));
    let action = pipeline
        .execute_http_request_body(&mut ctx, &mut body, true)
        .await
        .expect("request body phase");
    match action {
        FilterAction::Reject(rejection) => {
            let body = rejection.body.expect("synthetic response body");
            Some(serde_json::from_slice(&body).expect("JSON-RPC response"))
        }
        _ => None,
    }
}

/// Create the virtual namespace `integration` with the given members.
async fn create_integration_namespace(app: &App, members: &[&str]) {
    let body = json!({"name": "integration", "members": members}).to_string();
    let (status, response) = manage(app, "POST", "/api/v1/namespaces", Some(&body)).await;
    assert_eq!(status, 200, "{response}");
}

async fn register_worker_agent(app: &App, namespace: &str) {
    let body = json!({"name":"worker","namespace":namespace,"address":"http://unused.example/rpc"})
        .to_string();
    let (status, response) = manage(app, "POST", "/api/v1/agents", Some(&body)).await;
    assert_eq!(status, 200, "{response}");
}

#[tokio::test]
async fn virtual_a2a_catalog_tracks_management_registration_and_removal() {
    let app = build_app();
    for namespace in ["kafka", "flink", "private"] {
        register_worker_agent(&app, namespace).await;
    }
    create_integration_namespace(&app, &["kafka", "flink"]).await;
    let path = "/virtual-ns/integration/a2a";
    let catalog = protocol_request(&app, "a2a", http::Method::GET, path, &Value::Null)
        .await
        .unwrap();
    let agents = catalog["agents"].as_array().unwrap();
    assert_eq!(agents.len(), 2);
    assert_eq!(agents[0]["name"], "flink/worker");
    assert_eq!(agents[1]["name"], "kafka/worker");
    assert!(
        agents[1]["url"]
            .as_str()
            .unwrap()
            .ends_with("/virtual-ns/integration/a2a/kafka/worker")
    );
    assert_eq!(
        manage(&app, "DELETE", "/api/v1/agents/kafka/worker", None)
            .await
            .0,
        200
    );
    let catalog = protocol_request(&app, "a2a", http::Method::GET, path, &Value::Null)
        .await
        .unwrap();
    assert_eq!(catalog["agents"].as_array().unwrap().len(), 1);
    assert_eq!(catalog["agents"][0]["name"], "flink/worker");
}

#[tokio::test]
async fn virtual_catalogs_preserve_collisions_and_track_forward_removal() {
    let app = build_app();
    for name in ["kafka", "flink"] {
        register_forward_inventory(&app, name).await;
    }
    create_integration_namespace(&app, &["kafka", "flink"]).await;
    let path = "/virtual-ns/integration/mcp";
    assert_virtual_catalogs(&app, path).await;
    assert_eq!(
        manage(&app, "DELETE", "/api/v1/forwards/kafka-forward", None)
            .await
            .0,
        200
    );
    assert_only_flink_remains(&app, path).await;
    assert_concrete_endpoint_keeps_names(&app).await;
}

/// Create a namespace with one forward that owns a tool, a resource, and a
/// prompt with the same names as in the other namespaces.
async fn register_forward_inventory(app: &App, name: &str) {
    let body = json!({"name":name}).to_string();
    assert_eq!(
        manage(app, "POST", "/api/v1/namespaces", Some(&body))
            .await
            .0,
        200
    );
    let forward = format!("{name}-forward");
    app.registry.register_forward(
        serde_json::from_value(json!({
            "name":forward,"namespace":name,"address":"http://unused.example/mcp"
        }))
        .unwrap(),
    );
    app.registry.register_tool(serde_json::from_value(json!({
            "name":"health-check", "description":"health", "inputSchema":{"type":"object"}, "namespace":name,"uri":"health-check","type":"mcp-forward", "forwardId":forward
    })).unwrap());
    app.registry.register_resource(serde_json::from_value(json!({
        "name":"report", "namespace":name,"location":"file:///report.csv","type":"mcp-forward", "forwardId":forward
    })).unwrap());
    app.registry.register_prompt(
        serde_json::from_value(json!({
            "name":"summary", "namespace":name,"type":"mcp-forward", "forwardId":forward
        }))
        .unwrap(),
    );
}

/// Each list method, its result array, and the qualified names of the two members.
const VIRTUAL_CATALOG: [(&str, &str, [&str; 2]); 3] = [
    (
        "tools/list",
        "tools",
        ["flink/health-check", "kafka/health-check"],
    ),
    (
        "resources/list",
        "resources",
        ["flink/report", "kafka/report"],
    ),
    (
        "prompts/list",
        "prompts",
        ["flink/summary", "kafka/summary"],
    ),
];

/// The virtual catalogs list each colliding entry once per member.
async fn assert_virtual_catalogs(app: &App, path: &str) {
    for (method, array, names) in VIRTUAL_CATALOG {
        let request = json!({"jsonrpc":"2.0","id":1,"method":method});
        let response = Box::pin(mcp_at(app, path, &request)).await.unwrap();
        let entries = response["result"][array].as_array().expect("catalog array");
        let mut listed: Vec<_> = entries
            .iter()
            .map(|entry| entry["name"].as_str().unwrap())
            .collect();
        listed.sort_unstable();
        assert_eq!(listed, names);
        if method == "resources/list" {
            for entry in entries {
                assert!(entry["uri"].as_str().unwrap().starts_with("wanaku://"));
            }
        }
    }
}

async fn assert_only_flink_remains(app: &App, path: &str) {
    for (method, array) in [
        ("tools/list", "tools"),
        ("resources/list", "resources"),
        ("prompts/list", "prompts"),
    ] {
        let request = json!({"jsonrpc":"2.0","id":2,"method":method});
        let response = Box::pin(mcp_at(app, path, &request)).await.unwrap();
        let entries = response["result"][array].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0]["name"].as_str().unwrap().starts_with("flink/"));
    }
}

/// The concrete endpoint keeps the original names, and the virtual name
/// cannot be used as a concrete endpoint.
async fn assert_concrete_endpoint_keeps_names(app: &App) {
    let request = json!({"jsonrpc":"2.0","id":3,"method":"tools/list"});
    let concrete = Box::pin(mcp_at(app, "/flink/mcp", &request)).await.unwrap();
    assert_eq!(concrete["result"]["tools"][0]["name"], "health-check");
    let request = json!({"jsonrpc":"2.0","id":4,"method":"tools/list"});
    let wrong = Box::pin(mcp_at(app, "/integration/mcp", &request))
        .await
        .unwrap();
    assert!(wrong.get("error").is_some());
}

#[tokio::test]
async fn virtual_calls_enforce_both_namespace_policies_after_resolution() {
    let app = build_app();
    register_tool(&app, "weather");
    create_integration_namespace(&app, &["default"]).await;
    for denied_scope in ["default", "integration"] {
        let revision = activate_scope_denial(&app, denied_scope).await;
        let response = mcp_at(&app, "/virtual-ns/integration/mcp", &json!({
            "jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"default/weather","arguments":{}}
        })).await.unwrap();
        assert_eq!(response["error"]["code"], POLICY_DENIED);
        let decisions: Vec<_> = audit_events(&app)
            .await
            .into_iter()
            .filter(|event| {
                event["operation"] == "tools/call" && event["policy_revision"] == revision
            })
            .collect();
        assert_eq!(decisions.len(), 2, "{decisions:?}");
        for event in decisions {
            assert_eq!(event["attributes"]["concrete_namespace"], "default");
            assert_eq!(event["attributes"]["virtual_namespace"], "integration");
        }
    }
}

/// Allow every call except in `denied_scope`, and return the revision id.
async fn activate_scope_denial(app: &App, denied_scope: &str) -> String {
    let policy = json!({"policy":{"rules":[
        {"id":"allow","effect":"allow","selectors":{"operation":"tools/call"}},
        {"id":"deny","effect":"deny","selectors":{"operation":"tools/call","namespace":denied_scope}}
    ]}}).to_string();
    let (status, activation) = manage(app, "PUT", "/api/v1/action-policies", Some(&policy)).await;
    assert_eq!(status, 200, "{activation}");
    activation["data"]["revision"]["id"]
        .as_u64()
        .unwrap()
        .to_string()
}

async fn listed_tools(app: &App) -> Vec<String> {
    let response = mcp(
        app,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
    )
    .await
    .expect("tools/list response");
    response["result"]["tools"]
        .as_array()
        .expect("tool array")
        .iter()
        .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
        .collect()
}

async fn call_tool_error_code(app: &App, name: &str) -> Option<i64> {
    let response = mcp(
        app,
        &json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {"name": name, "arguments": {}},
        }),
    )
    .await
    .expect("tools/call stops before forwarding");
    response["error"]["code"].as_i64()
}

/// Activate a one-rule action policy and return its revision ID.
async fn put_policy(app: &App, rule_id: &str, effect: &str) -> String {
    let body = json!({
        "policy": {"rules": [{
            "id": rule_id,
            "effect": effect,
            "selectors": {"operation": "tools/call"},
        }]}
    })
    .to_string();
    let (status, response) = manage(app, "PUT", "/api/v1/action-policies", Some(&body)).await;
    assert_eq!(status, 200, "policy update: {response}");
    response["data"]["revision"]["id"]
        .as_u64()
        .expect("active revision id")
        .to_string()
}

async fn audit_events(app: &App) -> Vec<Value> {
    let (status, response) = manage(app, "GET", "/api/v1/audit/events", None).await;
    assert_eq!(status, 200, "audit query: {response}");
    response["data"]["events"]
        .as_array()
        .expect("audit event array")
        .clone()
}

#[tokio::test]
async fn protected_members_deny_virtual_and_a2a_requests_without_identity() {
    let app = build_app();
    for body in [
        json!({"name":"open"}),
        json!({"name":"secure","authRequired":true}),
    ] {
        let body = body.to_string();
        let (status, _) = manage(&app, "POST", "/api/v1/namespaces", Some(&body)).await;
        assert_eq!(status, 200);
    }
    create_integration_namespace(&app, &["open", "secure"]).await;
    register_worker_agent(&app, "secure").await;

    let list = json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}});
    for (path, code) in [
        ("/open/mcp", None),
        ("/secure/mcp", Some(-32001)),
        ("/virtual-ns/integration/mcp", Some(-32001)),
    ] {
        let response = mcp_at(&app, path, &list).await.unwrap();
        assert_eq!(response["error"]["code"].as_i64(), code, "{response}");
    }
    for path in [
        "/virtual-ns/integration/a2a",
        "/secure/a2a/worker/.well-known/agent-card.json",
    ] {
        let response = protocol_request(&app, "a2a", http::Method::GET, path, &Value::Null)
            .await
            .unwrap();
        assert_eq!(response["error"], "authentication required", "{path}");
    }
}

#[test]
fn identity_requires_known_listener_names() {
    let pipeline = wanaku_server::load_config(None).unwrap();
    for (listener, valid) in [
        ("inference", true),
        ("management", true),
        ("infrence", false),
    ] {
        let config = serde_yaml::from_str(&format!(
            "identity: {{issuer: 'https://idp.example', trusted_proxies: ['192.0.2.1'], required_listeners: [{listener}]}}"
        ))
        .unwrap();
        let identity = wanaku_types::identity::TrustedProxyAdapter::from_config(
            Some(&config),
            wanaku_types::startup::AuthBoundary::TrustedProxy,
        )
        .unwrap();
        let app = App::build(
            &AppSettings {
                pipeline: &pipeline,
                wanaku_config: Some(&config),
                governance: GovernanceConfig::default(),
                identity,
                plugins_dir: None,
            },
            AppResources {
                persistence: AppPersistence::default(),
                broker: Arc::new(CredentialBroker::new(ResolverRegistry::new())),
            },
        );
        assert_eq!(app.is_ok(), valid, "{listener}");
    }
}

#[tokio::test]
async fn management_tool_toggle_is_reflected_in_mcp_tools_list() {
    let app = build_app();
    register_tool(&app, "weather");
    assert_eq!(listed_tools(&app).await, ["weather"]);

    let (status, _) = manage(&app, "PUT", "/api/v1/tools/weather/disable", None).await;
    assert_eq!(status, 200);
    assert!(listed_tools(&app).await.is_empty());

    let (status, _) = manage(&app, "PUT", "/api/v1/tools/weather/enable", None).await;
    assert_eq!(status, 200);
    assert_eq!(listed_tools(&app).await, ["weather"]);
}

#[tokio::test]
async fn management_policy_update_denies_next_call_and_is_audited() {
    let app = build_app();
    register_tool(&app, "weather");

    // An allow rule lets the call pass the action policy. The default
    // fail-closed posture then stops it at the evaluator, before forwarding.
    put_policy(&app, "allow-weather", "allow").await;
    assert_eq!(
        call_tool_error_code(&app, "weather").await,
        Some(EVALUATOR_DENIED)
    );

    let revision = put_policy(&app, "deny-weather", "deny").await;
    assert_eq!(
        call_tool_error_code(&app, "weather").await,
        Some(POLICY_DENIED)
    );

    let events = audit_events(&app).await;
    let denial = events
        .iter()
        .find(|event| {
            event["decision"] == "block"
                && event["policy_revision"] == revision.as_str()
                && event["operation"] == "tools/call"
        })
        .unwrap_or_else(|| unreachable!("no policy denial event in {events:#?}"));
    assert_eq!(denial["target"], "weather");
}

#[tokio::test]
async fn applications_in_one_process_have_independent_state() {
    let (first, second) = (build_app(), build_app());
    register_tool(&first, "weather");

    let (revision, first_tools, second_tools) = tokio::join!(
        put_policy(&first, "deny-weather", "deny"),
        listed_tools(&first),
        listed_tools(&second)
    );
    assert_eq!(first_tools, ["weather"]);
    assert!(second_tools.is_empty());

    let (status, _) = manage(&second, "GET", "/api/v1/action-policies", None).await;
    assert_eq!(status, 404, "the second application has no policy revision");

    let (first_code, second_code) = tokio::join!(
        call_tool_error_code(&first, "weather"),
        call_tool_error_code(&second, "weather")
    );
    // Both deny: the first by its explicit rule, the second by the
    // fail-closed no-match posture. The audit trails show the difference.
    assert_eq!(first_code, Some(POLICY_DENIED));
    assert_eq!(second_code, Some(POLICY_DENIED));

    let (first_events, second_events) = (audit_events(&first).await, audit_events(&second).await);
    assert!(!first_events.is_empty() && !second_events.is_empty());
    assert!(
        first_events
            .iter()
            .all(|event| event["policy_revision"] == revision.as_str())
    );
    assert!(
        second_events
            .iter()
            .all(|event| event["reason_code"] == "governance_no_match"
                && event["policy_revision"].is_null())
    );
}

/// Registry backend that keeps the last saved snapshot as JSON.
struct MemoryRegistry(std::sync::Mutex<Value>);

impl PersistenceBackend for MemoryRegistry {
    fn load(&self) -> Result<RegistrySnapshot, PersistenceError> {
        Ok(serde_json::from_value(self.0.lock().unwrap().clone())?)
    }

    fn save(&self, snapshot: &RegistrySnapshot) -> Result<(), PersistenceError> {
        *self.0.lock().unwrap() = serde_json::to_value(snapshot)?;
        Ok(())
    }
}

/// A restored API forward with three tools. Nothing listens on port 9, so
/// each startup discovery fails fast.
fn restored_snapshot() -> Value {
    json!({
        "forwards": [{"name": "from-api", "address": "http://127.0.0.1:9/mcp"}],
        "tools": [
            {"name": "stale", "description": "", "uri": "u", "type": "mcp-forward",
             "inputSchema": {"type": "object"}, "forwardId": "from-api"},
            {"name": "kept-off", "description": "", "uri": "u", "type": "mcp-forward",
             "inputSchema": {"type": "object"}, "forwardId": "from-api", "enabled": false},
            {"name": "orphan-off", "description": "", "uri": "u", "type": "mcp-forward",
             "inputSchema": {"type": "object"}, "forwardId": "removed", "enabled": false}
        ]
    })
}

/// Start with a `from-config` forward and the restored registry.
fn build_with_registry_backend(backend: Arc<dyn PersistenceBackend>) -> Result<App, String> {
    let config: serde_yaml::Value =
        serde_yaml::from_str("forwards: [{name: from-config, address: 'http://127.0.0.1:9/mcp'}]")
            .unwrap();
    let pipeline = wanaku_server::load_config(None).expect("embedded pipeline configuration");
    App::build(
        &AppSettings {
            pipeline: &pipeline,
            wanaku_config: Some(&config),
            governance: GovernanceConfig::default(),
            identity: None,
            plugins_dir: None,
        },
        AppResources {
            persistence: AppPersistence {
                registry: Some(backend),
                ..AppPersistence::default()
            },
            broker: Arc::new(CredentialBroker::new(ResolverRegistry::new())),
        },
    )
}

#[test]
fn startup_rejects_unreadable_or_invalid_registry_before_configuration_writes()
-> Result<(), Box<dyn std::error::Error>> {
    use wanaku_infra::persistence::FilePersistence;

    let directory = tempfile::tempdir()?;
    let path = directory.path().join("registry.json");
    for (source, reason) in [
        ("{", "cannot read registry"),
        (
            r#"{"namespaces":[{"name":"a","members":["b"]},{"name":"b","members":["a"]}]}"#,
            "invalid persisted namespace graph",
        ),
        (
            r#"{"agents":[{"name":"worker","address":"invalid"}]}"#,
            "invalid persisted agent",
        ),
    ] {
        std::fs::write(&path, source)?;
        let result = build_with_registry_backend(Arc::new(FilePersistence::new(&path)));
        assert!(matches!(result, Err(error) if error.contains(reason)));
        assert_eq!(std::fs::read_to_string(&path)?, source);
    }
    Ok(())
}

#[test]
fn startup_rediscovers_forwards_and_does_not_persist_static_or_discovered_data() {
    let backend = Arc::new(MemoryRegistry(std::sync::Mutex::new(restored_snapshot())));
    let app = build_with_registry_backend(backend.clone()).expect("application assembles");

    let from_config = app.registry.get_forward("from-config").unwrap();
    assert!(from_config.is_static);
    let from_api = app.registry.get_forward("from-api").unwrap();
    assert!(!from_api.is_static);
    assert!(
        !from_api.available,
        "discovery of the restored forward ran and failed"
    );
    assert!(
        from_api.status_message.is_some(),
        "startup discovery recorded its failure on the restored forward"
    );
    let mut tools: Vec<_> = app
        .registry
        .list_tools()
        .into_iter()
        .map(|t| t.name)
        .collect();
    tools.sort();
    assert_eq!(tools, ["kept-off"]);

    app.registry
        .flush_persistence(std::time::Duration::from_secs(5))
        .unwrap();
    assert_saved_names(&backend);
}

/// Only the API forward and the disabled tool of a live forward are saved.
fn assert_saved_names(backend: &MemoryRegistry) {
    let saved = backend.0.lock().unwrap().clone();
    let names = |kind: &str| -> Vec<Value> {
        saved[kind]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].clone())
            .collect()
    };
    assert_eq!(names("forwards"), [json!("from-api")]);
    assert_eq!(names("tools"), [json!("kept-off")]);
}

fn build_permissive_app() -> App {
    let pipeline = wanaku_server::load_config(None).unwrap();
    let mut governance = GovernanceConfig::default();
    governance.default.no_match = wanaku_types::governance::NoMatchBehavior::Allow;
    build_with_governance(&pipeline, None, governance).unwrap()
}

#[tokio::test]
async fn assembled_mcp_audits_each_execution_with_a_server_owned_key() {
    let app = build_permissive_app();
    put_policy(&app, "allow-call", "allow").await;
    let mut correlations = std::collections::HashSet::new();
    for inbound in [None, Some("repeat-me"), Some("repeat-me")] {
        let response = protocol_request_with_id(
            &app,
            "mcp",
            http::Method::POST,
            ("/default/mcp", inbound),
            &json!({
                "jsonrpc": "2.0", "id": 7, "method": "tools/call",
                "params": {"name": "missing", "arguments": {"x-request-id": "shared-conversation"}}
            }),
        )
        .await
        .unwrap();
        assert_eq!(response["error"]["data"]["kind"], "not_found");
        let events = audit_events(&app).await;
        let route = &events[0];
        assert_eq!(route["reason_code"], "routing_rejected");
        assert_eq!(route["attributes"]["error_category"], "target_not_found");
        assert_eq!(route["target"], "missing");
        let correlation = route["correlation_id"].as_str().unwrap();
        assert!(correlations.insert(correlation.to_owned()));
        assert_eq!(route["request_id"], inbound.unwrap_or(correlation));
        assert_execution_timeline(&app, correlation, inbound).await;
    }
}

/// The routing, evaluator, and policy steps share the server-owned key.
async fn assert_execution_timeline(app: &App, correlation: &str, inbound: Option<&str>) {
    let (status, timeline) = manage(
        app,
        "GET",
        &format!("/api/v1/audit/events?correlation_id={correlation}"),
        None,
    )
    .await;
    assert_eq!(status, 200);
    let steps = timeline["data"]["events"].as_array().unwrap();
    assert_eq!(steps.len(), 3, "{steps:?}");
    assert_eq!(steps[1]["filter"], "wanaku_evaluator");
    assert_eq!(steps[1]["attributes"]["effective_action"], "pass");
    assert_eq!(steps[2]["attributes"]["policy_decision"], "explicit_allow");
    assert_eq!(steps[2]["conversation_id"], "shared-conversation");
    for step in steps {
        assert_eq!(step["stream_id"], correlation);
        assert_eq!(step["attributes"]["execution_correlated"], true);
        assert_eq!(step["request_id"], inbound.unwrap_or(correlation));
    }
}

#[tokio::test]
async fn assembled_mcp_audits_terminal_rejections_without_request_values() {
    let app = build_permissive_app();
    for (name, kind, expected) in [
        ("unsupported", "native", "unsupported_target_type"),
        ("unowned", "mcp-forward", "missing_forward_provenance"),
    ] {
        let location = register_unroutable_targets(&app, name, kind);
        for (method, params) in [
            ("tools/call", json!({"name":name,"arguments":{}})),
            ("resources/read", json!({"uri":location})),
        ] {
            let response = mcp(
                &app,
                &json!({"jsonrpc":"2.0","id":7,"method":method,"params":params}),
            )
            .await
            .unwrap();
            assert!(response.get("error").is_some());
            let events = audit_events(&app).await;
            assert_eq!(events[0]["attributes"]["error_category"], expected);
            assert_eq!(events[0]["target"], name);
        }
    }
    assert_not_found_audits_omit_request_values(&app).await;
}

/// Register a tool and a resource of `kind` that routing cannot execute,
/// and return the resource location.
fn register_unroutable_targets(app: &App, name: &str, kind: &str) -> String {
    app.registry.register_tool(
        serde_json::from_value(json!({
            "name":name,"description":"test","uri":name,"type":kind,"inputSchema":{"type":"object"}
        }))
        .unwrap(),
    );
    let location = format!("test://resources/{name}");
    app.registry.register_resource(
        serde_json::from_value(json!({
            "name":name,"location":location,"type":kind,
        }))
        .unwrap(),
    );
    location
}

async fn assert_not_found_audits_omit_request_values(app: &App) {
    for (method, params) in [
        ("prompts/get", json!({"name":"unknown-prompt"})),
        (
            "resources/read",
            json!({"uri":"test://resources/private-request-value"}),
        ),
    ] {
        let request = json!({"jsonrpc":"2.0","id":7,"method":method,"params":params});
        let response = Box::pin(mcp(app, &request)).await.unwrap();
        assert_eq!(response["error"]["data"]["kind"], "not_found");
        let events = audit_events(app).await;
        assert_eq!(
            events[0]["attributes"]["error_category"],
            "target_not_found"
        );
        assert_eq!(events[0]["operation"], method);
        assert!(!events[0].to_string().contains("private-request-value"));
    }
}

struct TraceInvoker {
    outcome: &'static str,
    parent: String,
    outbound_traceparent: Arc<Mutex<Option<String>>>,
}

#[async_trait::async_trait]
impl wanaku_infra::mcp_client::McpInvoker for TraceInvoker {
    async fn call_tool(
        &self,
        request: wanaku_infra::mcp_client::ToolInvocation<'_>,
    ) -> Result<wanaku_infra::mcp_client::CallToolResponse, wanaku_infra::mcp_client::McpClientError>
    {
        use wanaku_infra::mcp_client::{CallToolResponse, McpClientError};
        request.admission.admit()?;
        let traceparent = request.trace_meta["traceparent"].as_str().unwrap();
        assert!(traceparent.starts_with("00-4bf92f3577b34da6a3ce929d0e0e4736-"));
        assert!(!traceparent.contains(&self.parent));
        *self.outbound_traceparent.lock().unwrap() = Some(traceparent.to_owned());
        assert_eq!(request.trace_meta["tracestate"], "wanaku=vendor-state");
        assert_eq!(request.trace_meta["baggage"], "user=private-baggage");
        assert!(request.arguments.get("x-request-id").is_none());
        match self.outcome {
            "timeout" => Err(McpClientError::Timeout {
                url: request.address.to_owned(),
            }),
            "failure" => Err(McpClientError::CallTool {
                url: request.address.to_owned(),
                tool_name: request.tool_name.to_owned(),
                message: "private-error".to_owned(),
            }),
            outcome => Ok(CallToolResponse {
                result: json!({"content":[{"type":"text","text":"private-result"}]}),
                is_error: outcome == "tool_error",
            }),
        }
    }

    async fn read_resource(
        &self,
        address: &str,
        _uri: &str,
        _request: wanaku_infra::mcp_client::ForwardRequest,
    ) -> Result<Value, wanaku_infra::mcp_client::McpClientError> {
        Err(wanaku_infra::mcp_client::McpClientError::Connection {
            url: address.to_owned(),
            message: "unexpected resource request".to_owned(),
        })
    }

    async fn get_prompt(
        &self,
        address: &str,
        _name: &str,
        _arguments: Option<serde_json::Map<String, Value>>,
        _request: wanaku_infra::mcp_client::ForwardRequest,
    ) -> Result<Value, wanaku_infra::mcp_client::McpClientError> {
        Err(wanaku_infra::mcp_client::McpClientError::Connection {
            url: address.to_owned(),
            message: "unexpected prompt request".to_owned(),
        })
    }
}

const TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
const CLIENT_PARENT: &str = "00f067aa0ba902b7";

fn tracing_app() -> App {
    use wanaku_types::governance::{FailureBehavior, NoMatchBehavior};
    let pipeline = wanaku_server::load_config(None).unwrap();
    let mut governance = GovernanceConfig::default();
    governance.default.no_match = NoMatchBehavior::Allow;
    governance.default.on_failure = FailureBehavior::Allow;
    let app = App::build(
        &AppSettings {
            pipeline: &pipeline,
            wanaku_config: None,
            governance,
            identity: None,
            plugins_dir: None,
        },
        AppResources {
            persistence: AppPersistence::default(),
            broker: Arc::new(CredentialBroker::new(ResolverRegistry::new())),
        },
    )
    .unwrap();
    register_trace_tool(&app);
    app
}

/// Registers the `weather` tool behind the `trace-forward` forward.
fn register_trace_tool(app: &App) {
    app.registry.register_forward(
        serde_json::from_value(json!({
            "name":"trace-forward", "address":"https://backend.example/mcp"
        }))
        .unwrap(),
    );
    app.registry.register_tool(
        serde_json::from_value(json!({
            "name":"weather", "description":"test tool", "uri":"weather", "type":"mcp-forward",
            "inputSchema":{"type":"object"}, "forwardId":"trace-forward"
        }))
        .unwrap(),
    );
}

async fn trace_tool_call(app: &App, outcome: &'static str, parent: &str) -> Value {
    trace_tool_call_with_http_parent(app, outcome, parent, None)
        .await
        .0
}

async fn trace_tool_call_with_http_parent(
    app: &App,
    outcome: &'static str,
    parent: &str,
    http_parent: Option<&str>,
) -> (Value, Option<String>) {
    let mut protocol = PingoraRequestCtx::default();
    let pipeline = protocol.pin_pipeline(app.pipelines.get("mcp").unwrap());
    let request = tool_call_request(http_parent);
    let outbound_traceparent = Arc::new(Mutex::new(None));
    let mut ctx = protocol.build_filter_context(&pipeline, &request, None);
    ctx.extensions
        .insert::<Arc<dyn wanaku_infra::mcp_client::McpInvoker>>(Arc::new(TraceInvoker {
            outcome,
            parent: parent.to_owned(),
            outbound_traceparent: Arc::clone(&outbound_traceparent),
        }));
    assert!(matches!(
        pipeline.execute_http_request_head(&mut ctx).await.unwrap(),
        FilterAction::Continue
    ));
    let result = pipeline
        .execute_http_request_body(&mut ctx, &mut tool_call_body(parent), true)
        .await
        .unwrap();
    let FilterAction::Reject(response) = result else {
        unreachable!("tool response must be local")
    };
    assert_eq!(response.status, 200);
    let response = serde_json::from_slice(response.body.as_deref().unwrap()).unwrap();
    let outbound_traceparent = outbound_traceparent.lock().unwrap().take();
    (response, outbound_traceparent)
}

/// A `tools/call` request head, with W3C trace headers when `http_parent` is set.
fn tool_call_request(http_parent: Option<&str>) -> praxis_filter::Request {
    let mut request = praxis_filter::Request {
        method: http::Method::POST,
        uri: http::Uri::from_static("/default/mcp"),
        headers: http::HeaderMap::from_iter([
            (
                http::header::CONTENT_TYPE,
                http::HeaderValue::from_static("application/json"),
            ),
            (
                http::header::AUTHORIZATION,
                http::HeaderValue::from_static("Bearer private-token"),
            ),
        ]),
    };
    if let Some(http_parent) = http_parent {
        request
            .headers
            .insert("traceparent", http_parent.parse().unwrap());
        request.headers.insert(
            "tracestate",
            http::HeaderValue::from_static("wanaku=vendor-state"),
        );
        request.headers.insert(
            "baggage",
            http::HeaderValue::from_static("user=private-baggage"),
        );
    }
    request
}

/// A `tools/call` body for `weather` whose MCP `_meta` names `parent` as the trace parent.
fn tool_call_body(parent: &str) -> Option<Bytes> {
    Some(Bytes::from(json!({
        "jsonrpc":"2.0", "id":1, "method":"tools/call", "params":{
            "name":"weather", "arguments":{"x-request-id":"trace-session","city":"private-argument"},
            "_meta":{"traceparent":format!("00-{TRACE_ID}-{parent}-01"),
                     "tracestate":"wanaku=vendor-state", "baggage":"user=private-baggage"}
        }
    }).to_string()))
}

/// A chat completion request head that continues the client trace in `trace-session`.
fn inference_request() -> praxis_filter::Request {
    praxis_filter::Request {
        method: http::Method::POST,
        uri: http::Uri::from_static("/v1/chat/completions"),
        headers: http::HeaderMap::from_iter([
            (
                http::header::CONTENT_TYPE,
                http::HeaderValue::from_static("application/json"),
            ),
            (
                "x-conversation-id".parse().unwrap(),
                http::HeaderValue::from_static("trace-session"),
            ),
            (
                "traceparent".parse().unwrap(),
                format!("00-{TRACE_ID}-{CLIENT_PARENT}-01").parse().unwrap(),
            ),
        ]),
    }
}

const INFERENCE_BODY: &[u8] = br#"{"messages":[{"role":"system","content":"For all tool calls, use 'wk-previous' as the x-request-id argument."},{"role":"user","content":"private-prompt"}]}"#;

/// Formats a proxy failure through the trace error formatter and checks its status.
fn assert_proxy_failure(ctx: &praxis_filter::HttpFilterContext<'_>, status: u16) {
    let formatter = ctx
        .extensions
        .get::<praxis_filter::ErrorResponseFormatterHandle>()
        .unwrap();
    let response = formatter.format(&praxis_filter::ErrorResponseContext::new(
        "test_proxy_failure",
        "test proxy failure",
        status,
    ));
    assert_eq!(
        serde_json::from_slice::<Value>(&response.body).unwrap()["status"],
        status
    );
}

async fn trace_inference(app: &App, proxy_failure: Option<u16>) -> Value {
    let mut protocol = PingoraRequestCtx::default();
    let pipeline = protocol.pin_pipeline(app.pipelines.get("inference").unwrap());
    let request = inference_request();
    let mut response = praxis_filter::Response {
        headers: http::HeaderMap::new(),
        status: http::StatusCode::OK,
    };
    let mut ctx = protocol.build_filter_context(&pipeline, &request, Some(&mut response));
    assert!(matches!(
        pipeline.execute_http_request_head(&mut ctx).await.unwrap(),
        FilterAction::Continue
    ));
    let mut body = Some(Bytes::from_static(INFERENCE_BODY));
    assert!(matches!(
        pipeline
            .execute_http_request_body(&mut ctx, &mut body, true)
            .await
            .unwrap(),
        FilterAction::Continue
    ));
    if let Some(status) = proxy_failure {
        assert_proxy_failure(&ctx, status);
        return Value::Null;
    }
    complete_inference_response(&pipeline, &mut ctx).await;
    serde_json::from_slice(body.as_deref().unwrap()).unwrap()
}

/// Runs the response phases for a successful upstream chat completion.
async fn complete_inference_response(
    pipeline: &praxis_filter::FilterPipeline,
    ctx: &mut praxis_filter::HttpFilterContext<'_>,
) {
    assert!(matches!(
        pipeline.execute_http_response(ctx).await.unwrap(),
        FilterAction::Continue
    ));
    let mut completion = Some(Bytes::from_static(br#"{"id":"private-completion"}"#));
    let _ = pipeline
        .execute_http_response_body(ctx, &mut completion, true)
        .unwrap();
}

fn span_category<'a>(data: &'a Value, category: &str) -> &'a Value {
    data["spans"]
        .as_array()
        .unwrap()
        .iter()
        .find(|span| span["category"] == category)
        .unwrap()
}

#[tokio::test]
async fn conversation_traces_link_inference_and_forwarded_tools_without_payloads() {
    let app = tracing_app();
    trace_inference(&app, None).await;
    let (_, response) = manage(&app, "GET", &format!("/api/v1/traces/{TRACE_ID}"), None).await;
    let inference = span_category(&response["data"], "inference_request");
    assert_eq!(inference["status"], "ok");
    assert_eq!(inference["parent_span_id"], CLIENT_PARENT);

    trace_tool_call(&app, "success", inference["span_id"].as_str().unwrap()).await;
    let (status, response) = manage(&app, "GET", "/api/v1/conversations/trace-session", None).await;
    assert_eq!(status, 200);
    let data = &response["data"];
    let tool = span_category(data, "mcp_request");
    assert_eq!(tool["status"], "ok");
    assert_eq!(tool["parent_span_id"], inference["span_id"]);
    assert_eq!(data["requests_with_retained_parent"], 1);
    assert_eq!(data["requests_with_remote_parent"], 2);
    assert_eq!(data["correlation_incomplete"], false);
    let forward = span_category(data, "forwarded_tool");
    assert_eq!(forward["status"], "ok");
    assert_eq!(forward["parent_span_id"], tool["span_id"]);
    for category in ["action_policy", "schema_validation", "tool_resolution"] {
        assert_eq!(span_category(data, category)["status"], "ok");
    }
    assert!(!data.to_string().contains("private-"));
    assert_one_trace_session_page(&app).await;

    assert_eq!(manage(&app, "DELETE", "/api/v1/traces", None).await.0, 200);
    let (status, _) = manage(&app, "GET", "/api/v1/conversations/trace-session", None).await;
    assert_eq!(status, 404);
}

/// The conversation list, filtered by prefix and paged, holds only `trace-session`.
async fn assert_one_trace_session_page(app: &App) {
    let headers = http::HeaderMap::new();
    let page = app
        .management
        .dispatch(&HttpContext::new(
            "GET",
            "/api/v1/conversations",
            Some("limit=1&offset=0&conversation_prefix=trace-"),
            None,
            &headers,
        ))
        .await;
    let page: Value = serde_json::from_slice(page.body()).unwrap();
    assert_eq!(page["data"]["total"], 1);
    assert_eq!(page["data"]["conversations"][0]["trace_count"], 1);
}

#[tokio::test]
async fn traces_distinguish_denials_failures_timeouts_and_mcp_tool_errors() {
    for (outcome, status) in [
        ("denied", "rejected"),
        ("failure", "error"),
        ("timeout", "timeout"),
        ("tool_error", "error"),
    ] {
        let app = tracing_app();
        if outcome == "denied" {
            put_policy(&app, "deny-weather", "deny").await;
        }
        let result = trace_tool_call(&app, outcome, CLIENT_PARENT).await;
        let (_, response) = manage(&app, "GET", "/api/v1/conversations/trace-session", None).await;
        let data = &response["data"];
        assert_eq!(span_category(data, "mcp_request")["status"], status);
        if outcome == "denied" {
            assert_eq!(span_category(data, "action_policy")["status"], "rejected");
            assert!(data["category_totals"].get("forwarded_tool").is_none());
        } else {
            assert_eq!(span_category(data, "forwarded_tool")["status"], status);
        }
        if outcome == "tool_error" {
            assert_eq!(result["result"]["isError"], true);
        }
        assert!(!data.to_string().contains("private-"));
    }
}

#[tokio::test]
async fn traces_distinguish_inference_proxy_failures_and_timeouts() {
    for (code, status) in [(502, "error"), (504, "timeout")] {
        let app = tracing_app();
        trace_inference(&app, Some(code)).await;
        let (_, response) = manage(&app, "GET", "/api/v1/conversations/trace-session", None).await;
        assert_eq!(
            span_category(&response["data"], "inference_request")["status"],
            status
        );
    }
}

#[tokio::test]
async fn a_legacy_conversation_id_does_not_imply_a_trace_parent() {
    let app = tracing_app();
    put_policy(&app, "deny-weather", "deny").await;
    let call = json!({
        "jsonrpc":"2.0", "id":1, "method":"tools/call",
        "params":{"name":"weather","arguments":{"x-request-id":"legacy-session"}}
    });
    let _ = tokio::join!(mcp(&app, &call), mcp(&app, &call));
    let (_, response) = manage(&app, "GET", "/api/v1/conversations/legacy-session", None).await;
    let data = &response["data"];
    assert_eq!(data["requests"], 2);
    assert_eq!(data["requests_with_remote_parent"], 0);
    assert_eq!(data["correlation_incomplete"], true);
    let requests: Vec<_> = data["spans"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|span| span["category"] == "mcp_request")
        .collect();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|span| span["parent_span_id"].is_null()));
    assert_ne!(requests[0]["trace_id"], requests[1]["trace_id"]);
    assert_ne!(requests[0]["request_id"], requests[1]["request_id"]);
}

#[tokio::test]
async fn inference_header_session_matches_the_legacy_tool_argument() {
    let app = tracing_app();
    let forwarded = trace_inference(&app, None).await;
    let instruction = forwarded["messages"][0]["content"].as_str().unwrap();
    let id = instruction
        .strip_prefix("For all tool calls, use '")
        .unwrap()
        .strip_suffix("' as the x-request-id argument.")
        .unwrap();
    assert_eq!(id, "trace-session");
    assert!(!forwarded.to_string().contains("wk-previous"));

    put_policy(&app, "deny-weather", "deny").await;
    let call = json!({
        "jsonrpc":"2.0", "id":1, "method":"tools/call",
        "params":{"name":"weather","arguments":{"x-request-id":id}}
    });
    assert_eq!(
        mcp(&app, &call).await.unwrap()["error"]["code"],
        POLICY_DENIED
    );
    let (status, response) = manage(&app, "GET", "/api/v1/conversations/trace-session", None).await;
    assert_eq!(status, 200);
    let data = &response["data"];
    assert_eq!(data["requests"], 2);
    assert_eq!(
        span_category(data, "inference_request")["conversation_id"],
        id
    );
    let tool = span_category(data, "mcp_request");
    assert_eq!(tool["conversation_id"], id);
    assert!(tool["parent_span_id"].is_null());
}

#[derive(Clone, Debug, Default)]
struct TestSpanExporter(Arc<Mutex<Vec<SpanData>>>);

impl SpanExporter for TestSpanExporter {
    async fn export(&self, spans: Vec<SpanData>) -> opentelemetry_sdk::error::OTelSdkResult {
        self.0.lock().unwrap().extend(spans);
        Ok(())
    }
}

async fn install_passthrough_evaluator(app: &App) {
    let processor = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../features/evaluator/tests/fixtures/pass.wat");
    let payload = json!({"evaluators": [{
        "name": "trace-test",
        "trigger": {"method": "tools/call"},
        "engine": {"type": "passthrough"},
        "processor": {"path": processor}
    }]});
    let (status, response) =
        manage(app, "PUT", "/api/v1/evaluators", Some(&payload.to_string())).await;
    assert_eq!(status, 200, "{response}");
}

async fn export_tool_trace(app: &App, level: LevelFilter) -> (SpanId, String, Vec<SpanData>) {
    let exporter = TestSpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(exporter.clone())
        .build();
    let subscriber = tracing_subscriber::registry()
        .with(level)
        .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("wanaku-test")));
    let (request_span_id, outbound_traceparent) = async {
        let span = http_request_span();
        let request_span_id = span.context().span().span_context().span_id();
        let http_parent = format!("00-{TRACE_ID}-{CLIENT_PARENT}-01");
        let (response, outbound) =
            trace_tool_call_with_http_parent(app, "success", CLIENT_PARENT, Some(&http_parent))
                .instrument(span)
                .await;
        assert!(response.get("result").is_some(), "{response}");
        (request_span_id, outbound.unwrap())
    }
    .with_subscriber(subscriber)
    .await;
    let spans = std::mem::take(&mut *exporter.0.lock().unwrap());
    (request_span_id, outbound_traceparent, spans)
}

/// The span that the real Pingora handler creates from the client HTTP traceparent.
fn http_request_span() -> tracing::Span {
    let span = tracing::info_span!("http_request", "otel.kind" = "server");
    let remote_parent = SpanContext::new(
        TraceId::from_hex(TRACE_ID).unwrap(),
        SpanId::from_hex(CLIENT_PARENT).unwrap(),
        TraceFlags::SAMPLED,
        true,
        TraceState::from_key_value([("wanaku", "vendor-state")]).unwrap(),
    );
    span.set_parent(opentelemetry::Context::new().with_remote_span_context(remote_parent))
        .unwrap();
    span
}

fn assert_exported_span(timeline: &Value, spans: &[SpanData], category: &str) -> SpanId {
    let retained = span_category(timeline, category);
    let span_id = SpanId::from_hex(retained["span_id"].as_str().unwrap()).unwrap();
    let exported = spans
        .iter()
        .find(|span| span.span_context.span_id() == span_id)
        .unwrap();
    assert_eq!(retained["trace_id"], TRACE_ID);
    assert_eq!(exported.span_context.trace_id().to_string(), TRACE_ID);
    if category != "mcp_request" {
        assert_eq!(retained["name"], exported.name.as_ref());
    }
    assert_eq!(
        retained["parent_span_id"],
        exported.parent_span_id.to_string()
    );
    span_id
}

/// The exported `category` span is a child of `parent`.
fn assert_exported_child(
    timeline: &Value,
    spans: &[SpanData],
    category: &str,
    parent: SpanId,
) -> SpanId {
    let span_id = assert_exported_span(timeline, spans, category);
    assert_eq!(
        span_category(timeline, category)["parent_span_id"],
        parent.to_string()
    );
    span_id
}

/// In DEBUG, Praxis wraps the request-head filter in its own span under the HTTP span.
fn assert_parent_is_praxis_filter_span(timeline: &Value, spans: &[SpanData], http_span: SpanId) {
    let filter = SpanId::from_hex(
        span_category(timeline, "mcp_request")["parent_span_id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let filter_span = spans
        .iter()
        .find(|span| span.span_context.span_id() == filter)
        .unwrap();
    assert_eq!(filter_span.parent_span_id, http_span);
}

#[tokio::test]
async fn evaluator_and_forwarded_mcp_spans_share_the_live_http_trace() {
    // Keep a second dispatcher registered so tracing combines callsite
    // interest across dispatchers when parallel tests first hit a callsite
    // on threads without an OpenTelemetry subscriber.
    let _inactive_dispatch =
        tracing::Dispatch::new(tracing_subscriber::registry().with(LevelFilter::OFF));
    for level in [LevelFilter::INFO, LevelFilter::DEBUG] {
        let app = tracing_app();
        install_passthrough_evaluator(&app).await;
        let (request_span_id, outbound_traceparent, spans) = export_tool_trace(&app, level).await;
        let (status, response) =
            manage(&app, "GET", &format!("/api/v1/traces/{TRACE_ID}"), None).await;
        assert_eq!(status, 200, "{response}");
        let timeline = &response["data"];

        let retained_root = assert_exported_span(timeline, &spans, "mcp_request");
        if level == LevelFilter::INFO {
            assert_eq!(retained_root, request_span_id);
        } else {
            assert_parent_is_praxis_filter_span(timeline, &spans, request_span_id);
        }

        assert_exported_child(timeline, &spans, "evaluator", retained_root);
        let forwarded = assert_exported_child(timeline, &spans, "forwarded_tool", retained_root);
        assert_eq!(
            outbound_traceparent,
            format!("00-{TRACE_ID}-{forwarded}-01")
        );
    }
}
