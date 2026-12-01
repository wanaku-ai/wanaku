use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use http::{HeaderMap, HeaderValue, StatusCode, header};
use pingora_core::services::background::BackgroundService;
use praxis_filter::{FilterAction, Request};
use praxis_protocol::http::pingora::context::PingoraRequestCtx;
use serde_json::{Value, json};
use wanaku_types::credentials::ResolverRegistry;
use wanaku_types::feature::HttpContext;
use wanaku_types::governance::{FailureBehavior, NoMatchBehavior};
use wanaku_types::registry::ForwardRegistry;
use wiremock::{Mock, MockServer, Request as UpstreamRequest, ResponseTemplate, matchers::method};

use super::{App, AppPersistence, AppResources, AppSettings, discover_forwards};
use std::sync::Arc;
use wanaku_infra::credentials::CredentialBroker;
use wanaku_infra::registry::RuntimeRegistry;
use wanaku_types::governance::GovernanceConfig;
use wanaku_types::registry::ForwardEntry;

type TestError = Box<dyn std::error::Error + Send + Sync>;
type TestResult = Result<(), TestError>;

const COUNT: usize = 64;
const WAIT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy)]
enum Publication {
    Replacement,
    Refresh,
    Reconnect,
    Startup,
}

impl Publication {
    fn previously_available(self) -> bool {
        matches!(self, Self::Replacement | Self::Refresh)
    }
}

async fn upstream(new: Arc<AtomicBool>) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(move |request: &UpstreamRequest| {
            let version = if new.load(Ordering::Relaxed) {
                "new"
            } else {
                "old"
            };
            let body = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
            upstream_response(&body, version)
        })
        .mount(&server)
        .await;
    server
}

#[expect(clippy::too_many_lines, reason = "MCP responses for the test upstream")]
fn upstream_response(body: &Value, version: &str) -> ResponseTemplate {
    let names = (0..COUNT).map(|index| format!("{version}-{index}"));
    let result = match body["method"].as_str() {
        Some("initialize") => json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {"tools": {}, "resources": {}, "prompts": {}},
            "serverInfo": {"name": version, "version": "1"}
        }),
        Some("notifications/initialized") => return ResponseTemplate::new(202),
        Some("tools/list") => {
            let tools: Vec<_> = names
                .chain(["echo".to_owned()])
                .map(|name| {
                    json!({
                        "name": name, "description": version, "inputSchema": {"type":"object"}
                    })
                })
                .collect();
            json!({"tools": tools})
        }
        Some("resources/list") => {
            let resources: Vec<_> = names
                .chain(["notes".to_owned()])
                .map(|name| {
                    json!({
                        "name": name, "uri": format!("test://{name}")
                    })
                })
                .collect();
            json!({"resources": resources})
        }
        Some("resources/templates/list") => json!({"resourceTemplates": []}),
        Some("prompts/list") => {
            let prompts: Vec<_> = names
                .chain(["greet".to_owned()])
                .map(|name| json!({"name": name}))
                .collect();
            json!({"prompts": prompts})
        }
        Some("tools/call") => json!({"content":[{"type":"text","text":version}]}),
        Some("resources/read") => json!({"contents":[{"uri":"test://notes","text":version}]}),
        Some("prompts/get") => {
            json!({"messages":[{"role":"user","content":{"type":"text","text":version}}]})
        }
        _ => return ResponseTemplate::new(400),
    };
    ResponseTemplate::new(200)
        .set_body_json(json!({"jsonrpc":"2.0", "id":body["id"], "result":result}))
}

fn app() -> Result<App, TestError> {
    let pipeline = crate::load_config(None)?;
    let mut governance = GovernanceConfig::default();
    governance.default.no_match = NoMatchBehavior::Allow;
    governance.default.on_failure = FailureBehavior::Allow;
    Ok(App::build(
        &AppSettings {
            pipeline: &pipeline,
            wanaku_config: None,
            governance,
            plugins_dir: None,
        },
        AppResources {
            persistence: AppPersistence::default(),
            broker: Arc::new(CredentialBroker::new(ResolverRegistry::new())),
        },
    )?)
}

async fn manage(app: &App, path: &str, query: Option<&str>, body: Option<&str>) -> StatusCode {
    let headers = HeaderMap::new();
    let context = HttpContext::new("POST", path, query, body, &headers);
    Box::pin(app.management.dispatch(&context)).await.status()
}

async fn call(app: &App, method: &str, params: Value) -> Result<Value, TestError> {
    let swap = app.pipelines.get("mcp").ok_or("missing MCP pipeline")?;
    let mut protocol = PingoraRequestCtx::default();
    let pipeline = protocol.pin_pipeline(swap);
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    let request = Request {
        method: http::Method::POST,
        uri: "/default/mcp".parse()?,
        headers,
    };
    let mut ctx = protocol.build_filter_context(&pipeline, &request, None);
    let mut body = Some(Bytes::from(
        json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string(),
    ));
    let FilterAction::Reject(reply) =
        Box::pin(pipeline.execute_http_request_body(&mut ctx, &mut body, true)).await?
    else {
        return Err("expected MCP response".into());
    };
    Ok(serde_json::from_slice(
        reply.body.as_deref().ok_or("missing MCP body")?,
    )?)
}

async fn call_all(app: &App) -> Result<[Value; 3], TestError> {
    let (tool, resource, prompt) = tokio::try_join!(
        Box::pin(call(app, "tools/call", json!({"name": "echo"}))),
        Box::pin(call(app, "resources/read", json!({"uri": "test://notes"}))),
        Box::pin(call(app, "prompts/get", json!({"name": "greet"}))),
    )?;
    Ok([tool, resource, prompt])
}

fn from_version([tool, resource, prompt]: &[Value; 3], version: &str) -> bool {
    tool["result"]["content"][0]["text"] == version
        && resource["result"]["contents"][0]["text"] == version
        && prompt["result"]["messages"][0]["content"]["text"] == version
}

fn assert_list(names: impl Iterator<Item = String>, version: Option<&str>) {
    let mut names: Vec<_> = names.collect();
    let mut expected: Vec<_> = version
        .into_iter()
        .flat_map(|version| (0..COUNT).map(move |index| format!("{version}-{index}")))
        .collect();
    names.sort_unstable();
    expected.sort_unstable();
    assert_eq!(names, expected);
}

fn assert_readers(registry: &RuntimeRegistry, publication: Publication) {
    let snapshot = registry.forward_inventory_snapshot();
    assert_eq!(snapshot.forwards.len(), 1);
    let forward = &snapshot.forwards[0];
    let version = forward
        .server_info
        .as_ref()
        .map(|info| info.server_name.as_str());
    assert!(
        matches!(version, Some("old" | "new"))
            || (matches!(publication, Publication::Startup) && version.is_none()),
        "unexpected forward generation: {version:?}"
    );
    if let Some(echo) = snapshot.tools.iter().find(|tool| tool.name == "echo") {
        assert_eq!(echo.uri, forward.address);
        assert_eq!(Some(echo.description.as_str()), version);
    } else {
        assert!(version.is_none());
    }
    assert_list(
        snapshot
            .tools
            .into_iter()
            .map(|tool| tool.name)
            .filter(|name| name != "echo"),
        version,
    );
    assert_list(
        snapshot
            .resources
            .into_iter()
            .map(|resource| resource.name)
            .filter(|name| name != "notes"),
        version,
    );
    assert_list(
        snapshot
            .prompts
            .into_iter()
            .map(|prompt| prompt.name)
            .filter(|name| name != "greet"),
        version,
    );

    match registry.resolve_tool("default", "echo") {
        Some((tool, Some(owner))) => {
            if publication.previously_available() {
                assert!(owner.forward.available);
            }
            assert_eq!(tool.uri, owner.forward.address);
            assert_eq!(
                Some(tool.description.as_str()),
                owner
                    .forward
                    .server_info
                    .as_ref()
                    .map(|info| info.server_name.as_str())
            );
        }
        selection => assert!(
            matches!(publication, Publication::Startup) && selection.is_none(),
            "echo and its owner must resolve together"
        ),
    }
}

fn published(registry: &RuntimeRegistry) -> bool {
    registry
        .get_forward("remote")
        .and_then(|forward| forward.server_info)
        .is_some_and(|info| info.server_name == "new")
}

async fn read_during_publication(
    app: Arc<App>,
    publication: Publication,
    started: tokio::sync::oneshot::Sender<()>,
) -> TestResult {
    assert_readers(&app.registry, publication);
    let before = Box::pin(call_all(&app)).await?;
    if publication.previously_available() {
        assert!(from_version(&before, "old"), "{before:?}");
    } else {
        assert!(
            before
                .iter()
                .all(|response| response.get("error").is_some()),
            "{before:?}"
        );
    }
    started
        .send(())
        .map_err(|()| "publisher stopped before reader was ready")?;
    let lists = async {
        while !published(&app.registry) {
            assert_readers(&app.registry, publication);
            tokio::task::yield_now().await;
        }
    };
    let calls = async {
        loop {
            let replies = Box::pin(call_all(&app)).await?;
            if from_version(&replies, "new") && published(&app.registry) {
                return Ok::<_, TestError>(());
            }
            if publication.previously_available() {
                assert!(
                    replies
                        .iter()
                        .all(|response| response.get("result").is_some()),
                    "call failed during discovery: {replies:?}"
                );
            }
        }
    };
    tokio::time::timeout(WAIT, async { tokio::join!(lists, calls) })
        .await?
        .1
}

async fn publish(app: &Arc<App>, publication: Publication, definition: &str) -> TestResult {
    match publication {
        Publication::Replacement => assert_eq!(
            manage(
                app,
                "/api/v1/forwards",
                Some("replace=true"),
                Some(definition)
            )
            .await,
            StatusCode::OK,
        ),
        Publication::Refresh => assert_eq!(
            manage(app, "/api/v1/forwards/remote/refreshes", None, None).await,
            StatusCode::OK,
        ),
        Publication::Reconnect => {
            let (shutdown, watch) = tokio::sync::watch::channel(false);
            let service = crate::management::reconnect_service(
                app.registry.clone(),
                app.broker.clone(),
                None,
                Duration::from_millis(5),
            );
            let wait = async {
                loop {
                    if app
                        .registry
                        .get_forward("remote")
                        .is_some_and(|forward| forward.available)
                    {
                        shutdown.send(true)?;
                        return Ok::<_, TestError>(());
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            };
            tokio::join!(service.start(watch), wait).1?;
        }
        Publication::Startup => {
            let app = Arc::clone(app);
            tokio::task::spawn_blocking(move || {
                discover_forwards(&app.registry, &app.broker, None)
            })
            .await??;
        }
    }
    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "set up and race the production publication entry points"
)]
async fn publication_race(publication: Publication) -> TestResult {
    let app = Arc::new(app()?);
    let new = Arc::new(AtomicBool::new(false));
    let old_server = upstream(new.clone()).await;
    let new_server = if matches!(publication, Publication::Replacement) {
        Some(upstream(Arc::new(AtomicBool::new(true))).await)
    } else {
        None
    };
    let old_definition = json!({"name": "remote", "address": old_server.uri()}).to_string();
    let definition = new_server.as_ref().map_or_else(
        || old_definition.clone(),
        |server| json!({"name": "remote", "address": server.uri()}).to_string(),
    );
    if matches!(publication, Publication::Startup) {
        let mut forward: ForwardEntry = serde_json::from_str(&definition)?;
        forward.available = false;
        forward.is_static = true;
        app.registry.try_register_forward(forward)?;
    } else {
        assert_eq!(
            manage(&app, "/api/v1/forwards", None, Some(&old_definition)).await,
            StatusCode::OK
        );
        if matches!(publication, Publication::Reconnect) {
            let request = app
                .registry
                .begin_forward_refresh("remote")
                .ok_or("missing forward")?;
            app.registry
                .publish_forward_discovery(request, Err("disconnected".to_owned()))?;
        }
    }
    let (started, ready) = tokio::sync::oneshot::channel();
    let (reader_app, runtime) = (Arc::clone(&app), tokio::runtime::Handle::current());
    let reader = tokio::task::spawn_blocking(move || {
        runtime.block_on(Box::pin(read_during_publication(
            reader_app,
            publication,
            started,
        )))
    });
    tokio::time::timeout(WAIT, ready).await??;
    if new_server.is_none() {
        new.store(true, Ordering::Relaxed);
    }
    tokio::time::timeout(WAIT, Box::pin(publish(&app, publication, &definition))).await??;
    reader.await??;
    assert!(published(&app.registry));
    assert_readers(&app.registry, Publication::Refresh);
    Ok(())
}

#[tokio::test]
async fn replacement_publishes_complete_inventory() -> TestResult {
    Box::pin(publication_race(Publication::Replacement)).await
}

#[tokio::test]
async fn refresh_publishes_complete_inventory() -> TestResult {
    Box::pin(publication_race(Publication::Refresh)).await
}

#[tokio::test]
async fn reconnect_publishes_complete_inventory() -> TestResult {
    Box::pin(publication_race(Publication::Reconnect)).await
}

#[tokio::test]
async fn startup_publishes_complete_inventory() -> TestResult {
    Box::pin(publication_race(Publication::Startup)).await
}
