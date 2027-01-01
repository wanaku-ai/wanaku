mod agents;
mod handlers;
#[cfg(test)]
mod interaction_tests;
mod persistence;
mod reconnect;
mod response;
mod routes;
#[cfg(feature = "ui")]
mod ui;

pub use handlers::{
    PreparedForwardUpdate, apply_forward_update, discover_and_update_forward,
    prepare_forward_update,
};
pub use persistence::{RegistryPersistenceService, registry_persistence_service};
pub use reconnect::{ForwardReconnectService, reconnect_service};

use std::net::IpAddr;
use std::sync::Arc;

use async_trait::async_trait;
use http::{Response, StatusCode};
use pingora_core::apps::http_app::ServeHttp;
use pingora_core::protocols::http::ServerSession;

use wanaku_infra::credentials::{CredentialAuditSink, CredentialBroker};
use wanaku_infra::registry::RuntimeRegistry;
use wanaku_types::feature::{Feature, HttpContext};
use wanaku_types::identity::{
    MANAGEMENT_LISTENER, RequestIdentity, TrustedProxyAdapter, strip_identity_headers,
};

use self::handlers::{
    handle_binding_delete, handle_binding_get, handle_binding_list, handle_binding_write,
    handle_forward_create, handle_forward_delete, handle_forward_get, handle_forward_list,
    handle_forward_refresh, handle_info, handle_namespace_create, handle_namespace_delete,
    handle_namespace_get, handle_namespace_list, handle_namespace_update, handle_prompt_delete,
    handle_prompt_get, handle_prompt_list, handle_prompt_set_enabled, handle_resource_delete,
    handle_resource_get, handle_resource_list, handle_resource_set_enabled, handle_statistics,
    handle_tool_delete, handle_tool_get, handle_tool_list, handle_tool_set_enabled,
    namespace_param, registry_unavailable, replace_requested,
};
#[cfg(feature = "ui")]
use self::response::redirect_response;
use self::response::{raw_json_response, read_body};
use self::routes::{
    BindingRoute, ForwardRoute, ManagementRoute, NamespaceRoute, PromptRoute, ResourceRoute,
    ToolRoute, resolve_binding_route, resolve_forward_route, resolve_management_route,
    resolve_namespace_route, resolve_prompt_route, resolve_resource_route, resolve_tool_route,
};
use crate::http_response::{json_err, json_ok};

#[derive(Clone)]
pub struct WanakuManagementService {
    writers: Arc<tokio::sync::Semaphore>,
    registry: RuntimeRegistry,
    broker: Arc<CredentialBroker>,
    audit_sink: Option<Arc<dyn CredentialAuditSink>>,
    features: Arc<Vec<Box<dyn Feature>>>,
    identity: Option<Arc<TrustedProxyAdapter>>,
    #[cfg(feature = "ui")]
    ui_path: Option<std::path::PathBuf>,
}

impl WanakuManagementService {
    pub fn new(
        registry: RuntimeRegistry,
        broker: Arc<CredentialBroker>,
        audit_sink: Option<Arc<dyn CredentialAuditSink>>,
        features: Vec<Box<dyn Feature>>,
    ) -> Self {
        #[cfg(feature = "ui")]
        let ui_path = wanaku_types::config::ENV.ui_path.clone();
        #[cfg(feature = "ui")]
        if let Some(p) = &ui_path {
            tracing::info!(path = %p.display(), "Admin UI serving enabled");
        }

        Self {
            registry,
            broker,
            audit_sink,
            features: Arc::new(features),
            writers: Arc::new(tokio::sync::Semaphore::new(16)),
            identity: None,
            #[cfg(feature = "ui")]
            ui_path,
        }
    }

    /// Attach the configured request identity adapter.
    #[must_use]
    pub fn with_identity(mut self, identity: Option<Arc<TrustedProxyAdapter>>) -> Self {
        self.identity = identity;
        self
    }

    /// Establish the identity of one request and remove its identity headers.
    /// Returns an HTTP 401 response when the listener requires an identity.
    fn identify(
        &self,
        peer: Option<IpAddr>,
        path: &str,
        headers: &mut http::HeaderMap,
    ) -> Result<Option<RequestIdentity>, Response<Vec<u8>>> {
        let adapter = self.identity.as_ref();
        let identity = adapter.and_then(|adapter| adapter.resolve(peer, headers));
        strip_identity_headers(headers);
        let required = adapter.is_some_and(|adapter| adapter.requires(MANAGEMENT_LISTENER));
        if required && identity.is_none() && !matches!(path, "/health" | "/healthz") {
            return Err(json_err(
                StatusCode::UNAUTHORIZED,
                wanaku_filters::identity::IDENTITY_REQUIRED_MESSAGE,
            ));
        }
        Ok(identity)
    }

    /// The embedded admin UI response, when the path belongs to the UI.
    #[cfg(feature = "ui")]
    fn ui_response(&self, path: &str) -> Option<Response<Vec<u8>>> {
        if path == "/" {
            return Some(redirect_response("/admin/"));
        }
        path.starts_with("/admin")
            .then(|| ui::serve_ui(&self.ui_path, path))
    }

    /// Dispatch one management API request.
    ///
    /// The Pingora service and the in-process server tests use this entry
    /// point. It does not serve the embedded admin UI.
    pub async fn dispatch(&self, ctx: &HttpContext<'_>) -> Response<Vec<u8>> {
        if !self.needs_write_permit(ctx) {
            return self.route(ctx, &self.registry).await;
        }
        let Ok(permit) = self.writers.clone().try_acquire_owned() else {
            return json_err(StatusCode::SERVICE_UNAVAILABLE, "management writers busy");
        };
        let service = self.clone();
        let method = ctx.method.to_owned();
        let path = ctx.path.to_owned();
        let query = ctx.query.map(str::to_owned);
        let body = ctx.body.map(str::to_owned);
        let headers = ctx.headers.clone();
        let identity = ctx.identity.cloned();
        // Feature handlers can use synchronous stores. Keep all mutation
        // handling off runtime workers, including the registry commit wait.
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let ctx = HttpContext::new(&method, &path, query.as_deref(), body.as_deref(), &headers)
                .with_identity(identity.as_ref());
            service.write(&ctx)
        })
        .await
        .unwrap_or_else(|_| {
            json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                "management writer unavailable",
            )
        })
    }

    fn needs_write_permit(&self, ctx: &HttpContext<'_>) -> bool {
        matches!(ctx.method, "POST" | "PUT" | "PATCH" | "DELETE")
            && !self
                .features
                .iter()
                .any(|feature| feature.bypasses_write_limit(ctx.method, ctx.path))
    }

    fn write(&self, ctx: &HttpContext<'_>) -> Response<Vec<u8>> {
        let runtime = tokio::runtime::Handle::current();
        if !registry_write(ctx) {
            return runtime.block_on(self.route(ctx, &self.registry));
        }
        let transaction = self.registry.begin_transaction();
        let response = runtime.block_on(self.route(ctx, transaction.registry()));
        if !response.status().is_success() {
            return response;
        }
        match transaction.commit() {
            Ok(()) => response,
            Err(_) => registry_unavailable(),
        }
    }

    async fn route(&self, ctx: &HttpContext<'_>, registry: &RuntimeRegistry) -> Response<Vec<u8>> {
        dispatch(
            ctx,
            registry,
            &self.broker,
            self.audit_sink.as_deref(),
            &self.features,
        )
        .await
    }
}

/// Whether the handler only changes the registry, and never waits for external
/// work. Such a handler runs inside one transaction. Forward create and refresh
/// contact the upstream first, so they open their own transaction afterwards.
fn registry_write(ctx: &HttpContext<'_>) -> bool {
    let (method, path) = (ctx.method, ctx.path);
    agents::owns(method, path)
        || !matches!(resolve_tool_route(method, path), ToolRoute::NotFound)
        || !matches!(
            resolve_resource_route(method, path),
            ResourceRoute::NotFound
        )
        || !matches!(resolve_prompt_route(method, path), PromptRoute::NotFound)
        || !matches!(
            resolve_namespace_route(method, path),
            NamespaceRoute::NotFound
        )
        || !matches!(resolve_binding_route(method, path), BindingRoute::NotFound)
        || matches!(resolve_forward_route(method, path), ForwardRoute::Delete(_))
}

/// The address of the TCP peer, without any forwarded address.
fn peer_ip(session: &ServerSession) -> Option<IpAddr> {
    session
        .client_addr()
        .and_then(|address| address.as_inet())
        .map(std::net::SocketAddr::ip)
}

#[async_trait]
impl ServeHttp for WanakuManagementService {
    async fn response(&self, http_session: &mut ServerSession) -> Response<Vec<u8>> {
        let req = http_session.req_header();
        let uri = &req.uri;
        let path = uri.path().to_owned();
        let query = uri.query().map(std::borrow::ToOwned::to_owned);
        let method = req.method.as_str().to_owned();
        let mut headers = req.headers.clone();
        let identity = match self.identify(peer_ip(http_session), &path, &mut headers) {
            Ok(identity) => identity,
            Err(response) => return response,
        };

        #[cfg(feature = "ui")]
        if let Some(response) = self.ui_response(&path) {
            return response;
        }

        let body = match method.as_str() {
            "POST" | "PUT" | "PATCH" if path.starts_with("/api/") => {
                match read_body(http_session).await {
                    Ok(b) => Some(b),
                    Err(resp) => return resp,
                }
            }
            _ => None,
        };

        let ctx = HttpContext::new(&method, &path, query.as_deref(), body.as_deref(), &headers)
            .with_identity(identity.as_ref());
        self.dispatch(&ctx).await
    }
}

pub(crate) async fn dispatch(
    ctx: &HttpContext<'_>,
    registry: &RuntimeRegistry,
    broker: &CredentialBroker,
    audit_sink: Option<&dyn CredentialAuditSink>,
    features: &[Box<dyn Feature>],
) -> Response<Vec<u8>> {
    if let Some(response) = dispatch_service(ctx, registry) {
        return response;
    }

    tracing::debug!(method = %ctx.method, path = %ctx.path, "management API request");

    let response = dispatch_tool(ctx, registry)
        .or_else(|| dispatch_resource(ctx, registry))
        .or_else(|| dispatch_prompt(ctx, registry))
        .or_else(|| dispatch_namespace(ctx, registry))
        .or_else(|| dispatch_binding(ctx, registry));
    if let Some(response) = response {
        return response;
    }
    if let Some(response) = dispatch_forward(ctx, registry, broker, audit_sink).await {
        return response;
    }

    for feature in features {
        if let Some(response) = feature.handle_route(ctx).await {
            return response;
        }
    }

    json_err(
        StatusCode::NOT_FOUND,
        StatusCode::NOT_FOUND.canonical_reason().unwrap_or_default(),
    )
}

/// Agent, health, OpenAPI, info, and statistics routes.
fn dispatch_service(
    ctx: &HttpContext<'_>,
    registry: &RuntimeRegistry,
) -> Option<Response<Vec<u8>>> {
    if let Some(response) = agents::dispatch(ctx, registry) {
        return Some(response);
    }
    if ctx.path == "/healthz" || ctx.path == "/health" {
        return Some(json_ok(&serde_json::json!({"status": "ok"})));
    }

    if ctx.path == "/openapi.json" {
        let openapi_body = crate::openapi::openapi_json();
        return Some(raw_json_response(openapi_body));
    }

    match resolve_management_route(ctx.method, ctx.path) {
        ManagementRoute::Info => Some(handle_info()),
        ManagementRoute::Statistics => Some(handle_statistics(registry)),
        ManagementRoute::NotFound => None,
    }
}

fn dispatch_tool(ctx: &HttpContext<'_>, registry: &RuntimeRegistry) -> Option<Response<Vec<u8>>> {
    match resolve_tool_route(ctx.method, ctx.path) {
        ToolRoute::List => Some(handle_tool_list(
            registry,
            ctx.headers,
            wanaku_types::config::ENV.mcp_public_url.as_deref(),
        )),
        ToolRoute::GetByName(name) => Some(handle_tool_get(
            registry,
            &namespace_param(ctx.query),
            &name,
        )),
        ToolRoute::Delete(name) => Some(handle_tool_delete(
            registry,
            &namespace_param(ctx.query),
            &name,
        )),
        ToolRoute::SetEnabled(name, enabled) => {
            let namespace = namespace_param(ctx.query);
            Some(handle_tool_set_enabled(
                registry, &namespace, &name, enabled,
            ))
        }
        ToolRoute::NotFound => None,
    }
}

fn dispatch_resource(
    ctx: &HttpContext<'_>,
    registry: &RuntimeRegistry,
) -> Option<Response<Vec<u8>>> {
    match resolve_resource_route(ctx.method, ctx.path) {
        ResourceRoute::List => Some(handle_resource_list(registry)),
        ResourceRoute::GetByName(name) => Some(handle_resource_get(
            registry,
            &namespace_param(ctx.query),
            &name,
        )),
        ResourceRoute::Delete(name) => Some(handle_resource_delete(
            registry,
            &namespace_param(ctx.query),
            &name,
        )),
        ResourceRoute::SetEnabled(name, enabled) => {
            let namespace = namespace_param(ctx.query);
            Some(handle_resource_set_enabled(
                registry, &namespace, &name, enabled,
            ))
        }
        ResourceRoute::NotFound => None,
    }
}

fn dispatch_prompt(ctx: &HttpContext<'_>, registry: &RuntimeRegistry) -> Option<Response<Vec<u8>>> {
    match resolve_prompt_route(ctx.method, ctx.path) {
        PromptRoute::List => Some(handle_prompt_list(registry)),
        PromptRoute::GetByName(name) => Some(handle_prompt_get(
            registry,
            &namespace_param(ctx.query),
            &name,
        )),
        PromptRoute::Delete(name) => Some(handle_prompt_delete(
            registry,
            &namespace_param(ctx.query),
            &name,
        )),
        PromptRoute::SetEnabled(name, enabled) => {
            let namespace = namespace_param(ctx.query);
            Some(handle_prompt_set_enabled(
                registry, &namespace, &name, enabled,
            ))
        }
        PromptRoute::NotFound => None,
    }
}

fn dispatch_namespace(
    ctx: &HttpContext<'_>,
    registry: &RuntimeRegistry,
) -> Option<Response<Vec<u8>>> {
    match resolve_namespace_route(ctx.method, ctx.path) {
        NamespaceRoute::List => Some(handle_namespace_list(registry)),
        NamespaceRoute::GetByName(name) => Some(handle_namespace_get(registry, &name)),
        NamespaceRoute::Create => Some(match ctx.body {
            Some(b) => handle_namespace_create(registry, b),
            None => json_err(StatusCode::BAD_REQUEST, "request body required"),
        }),
        NamespaceRoute::Update(id) => Some(match ctx.body {
            Some(b) => handle_namespace_update(registry, &id, b),
            None => json_err(StatusCode::BAD_REQUEST, "request body required"),
        }),
        NamespaceRoute::Delete(name) => Some(handle_namespace_delete(registry, &name)),
        NamespaceRoute::NotFound => None,
    }
}

fn dispatch_binding(
    ctx: &HttpContext<'_>,
    registry: &RuntimeRegistry,
) -> Option<Response<Vec<u8>>> {
    match resolve_binding_route(ctx.method, ctx.path) {
        BindingRoute::List => Some(handle_binding_list(registry)),
        BindingRoute::GetById(id) => Some(handle_binding_get(registry, &id)),
        BindingRoute::Create => Some(handle_binding_write(registry, None, ctx.body)),
        BindingRoute::Update(id) => Some(handle_binding_write(registry, Some(&id), ctx.body)),
        BindingRoute::Delete(id) => Some(handle_binding_delete(registry, &id)),
        BindingRoute::NotFound => None,
    }
}

async fn dispatch_forward(
    ctx: &HttpContext<'_>,
    registry: &RuntimeRegistry,
    broker: &CredentialBroker,
    audit_sink: Option<&dyn CredentialAuditSink>,
) -> Option<Response<Vec<u8>>> {
    match resolve_forward_route(ctx.method, ctx.path) {
        ForwardRoute::List => Some(handle_forward_list(registry)),
        ForwardRoute::GetByName(name) => Some(handle_forward_get(registry, &name)),
        ForwardRoute::Create => Some(match ctx.body {
            Some(b) => {
                let replace = replace_requested(ctx.query);
                handle_forward_create(registry, broker, audit_sink, b, replace).await
            }
            None => json_err(StatusCode::BAD_REQUEST, "request body required"),
        }),
        ForwardRoute::Delete(name) => {
            Some(handle_forward_delete(registry, broker, &name, ctx.query))
        }
        ForwardRoute::Refresh(name) => {
            Some(handle_forward_refresh(registry, broker, audit_sink, &name).await)
        }
        ForwardRoute::NotFound => None,
    }
}

#[cfg(test)]
mod dispatch_tests {
    use super::*;
    use wanaku_infra::registry::RuntimeRegistry;
    use wanaku_types::credentials::ResolverRegistry;
    use wanaku_types::feature::{Feature, HttpContext};

    fn test_broker() -> CredentialBroker {
        CredentialBroker::new(ResolverRegistry::new())
    }

    fn parse_body(resp: &http::Response<Vec<u8>>) -> serde_json::Value {
        serde_json::from_slice(resp.body()).unwrap_or_default()
    }

    fn data_field(resp: &http::Response<Vec<u8>>) -> serde_json::Value {
        let body = parse_body(resp);
        body.get("data").cloned().unwrap_or_default()
    }

    #[tokio::test]
    async fn dispatch_get_tools_returns_empty_list() {
        let registry = RuntimeRegistry::new();
        let headers = http::HeaderMap::new();
        let features: &[Box<dyn Feature>] = &[];
        let ctx = HttpContext::new("GET", "/api/v1/tools", None, None, &headers);

        let resp = dispatch(&ctx, &registry, &test_broker(), None, features).await;

        assert_eq!(resp.status(), 200);
        assert_eq!(data_field(&resp).as_array().map(|a| a.len()), Some(0));
    }

    #[tokio::test]
    async fn dispatch_unknown_path_returns_404() {
        let registry = RuntimeRegistry::new();
        let headers = http::HeaderMap::new();
        let features: &[Box<dyn Feature>] = &[];
        let ctx = HttpContext::new("GET", "/no/such/path", None, None, &headers);

        let resp = dispatch(&ctx, &registry, &test_broker(), None, features).await;

        assert_eq!(resp.status(), 404);
    }

    async fn check_writer_limit(
        service: &WanakuManagementService,
        ctx: &HttpContext<'_>,
    ) -> std::io::Result<()> {
        let permits = service
            .writers
            .try_acquire_many(16)
            .map_err(std::io::Error::other)?;
        assert_eq!(
            service.dispatch(ctx).await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(service.registry.persistence_status().last_error.is_none());
        drop(permits);
        Ok(())
    }

    #[tokio::test]
    async fn management_rejects_full_queue_and_failed_commit_before_publication()
    -> std::io::Result<()> {
        use wanaku_infra::persistence::FilePersistence;
        use wanaku_types::registry::NamespaceRegistry;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("registry.json");
        std::fs::create_dir(&path)?;
        let registry = RuntimeRegistry::with_persistence(Arc::new(FilePersistence::new(&path)));
        let service =
            WanakuManagementService::new(registry.clone(), Arc::new(test_broker()), None, vec![]);
        let headers = http::HeaderMap::new();
        let ctx = HttpContext::new(
            "POST",
            "/api/v1/namespaces",
            None,
            Some(r#"{"name":"test-ns"}"#),
            &headers,
        );
        check_writer_limit(&service, &ctx).await?;
        assert_eq!(
            service.dispatch(&ctx).await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert!(registry.persistence_status().last_error.is_some());
        assert!(registry.get_namespace("test-ns").is_none());
        std::fs::remove_dir(&path)?;
        assert_eq!(service.dispatch(&ctx).await.status(), StatusCode::OK);
        assert!(registry.get_namespace("test-ns").is_some());
        assert!(std::fs::read_to_string(path)?.contains("test-ns"));
        Ok(())
    }

    #[tokio::test]
    async fn plugin_proxy_calls_do_not_need_a_write_permit() -> Result<(), String> {
        let plugins = wanaku_feature_plugins::PluginsFeature::new(None);
        let service = WanakuManagementService::new(
            RuntimeRegistry::new(),
            Arc::new(test_broker()),
            None,
            vec![Box::new(plugins)],
        );
        let headers = http::HeaderMap::new();
        let _permits = service
            .writers
            .try_acquire_many(16)
            .map_err(|error| error.to_string())?;
        for (method, path, status) in [
            // The proxy handler ran: this plugin has no such service.
            ("POST", "/api/plugins/demo/service/items", 404),
            ("PUT", "/api/v1/plugins/demo/config", 503),
        ] {
            let ctx = HttpContext::new(method, path, None, Some("{}"), &headers);
            assert_eq!(service.dispatch(&ctx).await.status(), status, "{path}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn unrelated_write_during_discovery_keeps_both_results() {
        use wanaku_types::registry::{ForwardRegistry, NamespaceRegistry};
        use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

        let started = Arc::new(tokio::sync::Notify::new());
        let probe = started.clone();
        let upstream = MockServer::start().await;
        Mock::given(any())
            .respond_with(move |_: &Request| {
                probe.notify_one();
                ResponseTemplate::new(500).set_delay(std::time::Duration::from_millis(300))
            })
            .mount(&upstream)
            .await;
        let registry = RuntimeRegistry::new();
        let service =
            WanakuManagementService::new(registry.clone(), Arc::new(test_broker()), None, vec![]);
        let headers = http::HeaderMap::new();
        let forward = format!(r#"{{"name":"remote","address":"{}/mcp"}}"#, upstream.uri());
        let create = HttpContext::new("POST", "/api/v1/forwards", None, Some(&forward), &headers);
        let namespace = Some(r#"{"name":"test-ns"}"#);
        let write = HttpContext::new("POST", "/api/v1/namespaces", None, namespace, &headers);

        let (created, written) = tokio::join!(service.dispatch(&create), async {
            started.notified().await;
            let response = service.dispatch(&write).await;
            assert!(registry.get_forward("remote").is_none(), "still probing");
            response
        });

        assert_eq!(created.status(), 200);
        assert_eq!(written.status(), 200);
        assert!(registry.get_forward("remote").is_some());
        assert!(registry.get_namespace("test-ns").is_some());
    }

    #[tokio::test]
    async fn dispatch_post_namespace_create() {
        let registry = RuntimeRegistry::new();
        let headers = http::HeaderMap::new();
        let features: &[Box<dyn Feature>] = &[];
        let body = r#"{"name":"test-ns"}"#;
        let ctx = HttpContext::new("POST", "/api/v1/namespaces", None, Some(body), &headers);

        let resp = dispatch(&ctx, &registry, &test_broker(), None, features).await;

        assert_eq!(resp.status(), 200);
        let data = data_field(&resp);
        assert_eq!(data.get("name").and_then(|v| v.as_str()), Some("test-ns"));
    }

    #[tokio::test]
    async fn dispatch_health_returns_ok() {
        let registry = RuntimeRegistry::new();
        let headers = http::HeaderMap::new();
        let features: &[Box<dyn Feature>] = &[];
        let ctx = HttpContext::new("GET", "/healthz", None, None, &headers);

        let resp = dispatch(&ctx, &registry, &test_broker(), None, features).await;

        assert_eq!(resp.status(), 200);
        let body = parse_body(&resp);
        let data = body.get("data").cloned().unwrap_or_default();
        assert_eq!(data.get("status").and_then(|v| v.as_str()), Some("ok"));
    }

    #[tokio::test]
    async fn dispatch_info_returns_name_and_version() {
        let registry = RuntimeRegistry::new();
        let headers = http::HeaderMap::new();
        let features: &[Box<dyn Feature>] = &[];
        let ctx = HttpContext::new("GET", "/api/v1/management/info", None, None, &headers);

        let resp = dispatch(&ctx, &registry, &test_broker(), None, features).await;

        assert_eq!(resp.status(), 200);
        let data = data_field(&resp);
        assert!(data.get("name").and_then(|v| v.as_str()).is_some());
        assert!(data.get("version").and_then(|v| v.as_str()).is_some());
    }

    /// Test feature that owns only `GET /api/v1/tools-export`.
    struct ToolsExportFeature;

    #[async_trait]
    impl Feature for ToolsExportFeature {
        fn name(&self) -> &'static str {
            "tools-export"
        }

        fn register_filters(&self, _registry: &mut praxis_filter::FilterRegistry) {}

        fn pipeline_extensions(&self) -> Vec<Box<dyn praxis_filter::PipelineExtension>> {
            Vec::new()
        }

        async fn handle_route(&self, ctx: &HttpContext<'_>) -> Option<Response<Vec<u8>>> {
            match (ctx.method, ctx.path) {
                ("GET", "/api/v1/tools-export") => {
                    Some(json_ok(&serde_json::json!({"owner": "tools-export"})))
                }
                _ => None,
            }
        }

        fn load_yaml_config(&self, _root: &serde_yaml::Value) {}

        fn load_env_config(&self) {}
    }

    #[tokio::test]
    async fn dispatch_sibling_prefix_reaches_feature() {
        let registry = RuntimeRegistry::new();
        let headers = http::HeaderMap::new();
        let features: Vec<Box<dyn Feature>> = vec![Box::new(ToolsExportFeature)];
        let ctx = HttpContext::new("GET", "/api/v1/tools-export", None, None, &headers);

        let resp = dispatch(&ctx, &registry, &test_broker(), None, &features).await;

        assert_eq!(resp.status(), 200);
        let data = data_field(&resp);
        assert_eq!(
            data.get("owner").and_then(|v| v.as_str()),
            Some("tools-export")
        );
    }

    #[tokio::test]
    async fn dispatch_sibling_prefix_mutations_return_404() {
        use wanaku_types::registry::{ForwardRegistry, NamespaceRegistry};

        let registry = RuntimeRegistry::new();
        let headers = http::HeaderMap::new();
        let features: &[Box<dyn Feature>] = &[];
        let namespaces_before = registry.list_namespaces().len();
        let forwards_before = registry.list_forwards().len();

        let cases = [
            ("/api/v1/namespaces-extra", r#"{"name":"extra-ns"}"#),
            (
                "/api/v1/forwards-extra",
                r#"{"name":"extra-fwd","address":"http://127.0.0.1:1/mcp"}"#,
            ),
        ];
        for (path, body) in cases {
            let ctx = HttpContext::new("POST", path, None, Some(body), &headers);
            let resp = dispatch(&ctx, &registry, &test_broker(), None, features).await;
            assert_eq!(resp.status(), 404, "{path}");
        }

        assert_eq!(registry.list_namespaces().len(), namespaces_before);
        assert_eq!(registry.list_forwards().len(), forwards_before);
    }

    #[tokio::test]
    async fn dispatch_forward_delete_passes_label_precondition() {
        use wanaku_types::registry::{ForwardEntry, ForwardRegistry};
        let registry = RuntimeRegistry::new();
        registry.register_forward(ForwardEntry {
            is_static: false,
            name: "fwd".to_owned(),
            address: "http://x:1".to_owned(),
            namespace: None,
            server_info: None,
            labels: std::collections::HashMap::from([("owner".to_owned(), "b".to_owned())]),
            available: true,
            status_message: None,
            credential_bindings: std::collections::HashMap::new(),
        });
        let headers = http::HeaderMap::new();
        let features: &[Box<dyn Feature>] = &[];
        let path = "/api/v1/forwards/fwd";
        let stale = HttpContext::new("DELETE", path, Some("label.owner=a"), None, &headers);
        let owner = HttpContext::new("DELETE", path, Some("label.owner=b"), None, &headers);

        let conflict = dispatch(&stale, &registry, &test_broker(), None, features).await;
        let removed = dispatch(&owner, &registry, &test_broker(), None, features).await;

        assert_eq!(conflict.status(), 409);
        assert_eq!(removed.status(), 200);
        assert!(registry.get_forward("fwd").is_none());
    }

    #[tokio::test]
    async fn dispatch_post_without_body_returns_400() {
        let registry = RuntimeRegistry::new();
        let headers = http::HeaderMap::new();
        let features: &[Box<dyn Feature>] = &[];
        let ctx = HttpContext::new("POST", "/api/v1/namespaces", None, None, &headers);

        let resp = dispatch(&ctx, &registry, &test_broker(), None, features).await;

        assert_eq!(resp.status(), 400);
    }
}
