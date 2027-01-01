//! The initial, non-streaming A2A JSON-RPC boundary.
use bytes::{Bytes, BytesMut};
use praxis_filter::{
    BodyAccess, BodyMode, FilterAction, FilterError, HttpFilter, HttpFilterContext,
};
use serde::Deserialize;
use serde_json::Value;
use wanaku_filters::identity::{identity_missing, is_cors_preflight, unauthorized};
use wanaku_types::metadata::VIRTUAL_NAMESPACE_METADATA_KEY;

mod discovery;
mod request;
mod virtual_namespace;
use discovery::rewrite_card;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    public_url: String,
    #[serde(default)]
    managed: bool,
    #[serde(default = "default_agent")]
    agent: String,
    #[serde(default = "default_namespace")]
    namespace: String,
    #[serde(default = "default_limit")]
    max_body_bytes: usize,
}

fn default_agent() -> String {
    "a2a".to_owned()
}
fn default_namespace() -> String {
    "default".to_owned()
}
const fn default_limit() -> usize {
    1_048_576
}

pub struct A2aFilter {
    config: Config,
}

struct DiscoveryBody(BytesMut);

fn is_discovery_request(ctx: &HttpFilterContext<'_>) -> bool {
    ctx.request.method == http::Method::GET
        && (ctx.request.uri.path() == "/.well-known/agent-card.json"
            || ctx.get_metadata("wanaku.a2a.discovery") == Some("true"))
}

/// A managed agent route: namespace, agent name, card request, and virtual namespace.
type AgentRoute<'a> = (&'a str, &'a str, bool, Option<&'a str>);

/// Resolves a managed agent route and checks its HTTP method: GET for a card, POST for JSON-RPC.
fn agent_route<'a>(
    ctx: &HttpFilterContext<'_>,
    path: &'a str,
) -> Result<AgentRoute<'a>, FilterAction> {
    let route = matched_agent_route(ctx, path)?;
    let method = if route.2 {
        http::Method::GET
    } else {
        http::Method::POST
    };
    if ctx.request.method != method {
        return Err(route_error(405, "unsupported A2A HTTP method"));
    }
    Ok(route)
}

/// Matches a managed agent path. A virtual namespace route must name one of its members.
fn matched_agent_route<'a>(
    ctx: &HttpFilterContext<'_>,
    path: &'a str,
) -> Result<AgentRoute<'a>, FilterAction> {
    match virtual_namespace::route(path) {
        Some((group, namespace, name, card)) => {
            let allowed = ctx
                .extensions
                .get::<wanaku_infra::registry::RuntimeRegistry>()
                .is_some_and(|registry| registry.resolve_virtual_member(group, namespace));
            if !allowed {
                return Err(route_error(404, "A2A agent not found in virtual namespace"));
            }
            Ok((namespace, name, card, Some(group)))
        }
        None => match managed_route(path) {
            Some((namespace, name, card)) => Ok((namespace, name, card, None)),
            None => Err(route_error(404, "A2A agent route not found")),
        },
    }
}

/// The JSON-RPC ID of a request, or null when it is missing or invalid.
fn rpc_id(request: &Value) -> Value {
    request
        .get("id")
        .filter(|id| id.is_string() || id.is_number())
        .cloned()
        .unwrap_or(Value::Null)
}

const fn streaming_error_code(version: request::Version) -> i32 {
    match version {
        request::Version::V1 => -32004,
        request::Version::Legacy => -32602,
    }
}

impl A2aFilter {
    fn handle_request(
        &self,
        ctx: &mut HttpFilterContext<'_>,
        body: Option<&Bytes>,
    ) -> FilterAction {
        if ctx.get_metadata("wanaku.a2a.validated") == Some("true") {
            return FilterAction::Continue;
        }
        ctx.extra_request_headers
            .push(("Accept-Encoding".into(), "identity".to_owned()));
        if self.config.managed
            && let Some(action) = virtual_namespace::catalog(ctx, &self.config.public_url)
        {
            return action;
        }
        if let Err(action) = self.admit(ctx) {
            return action;
        }
        if is_discovery_request(ctx) {
            ctx.set_metadata("wanaku.a2a.discovery", "true");
            ctx.set_metadata("wanaku.a2a.validated", "true");
            return FilterAction::Continue;
        }
        if ctx.request.method != http::Method::POST
            || (ctx.request.uri.path() != "/" && !self.config.managed)
        {
            return rpc_error(&Value::Null, -32600, "Use POST / for A2A JSON-RPC.");
        }
        let action = self.handle_rpc_request(ctx, body);
        if matches!(action, FilterAction::Continue) {
            ctx.set_metadata("wanaku.a2a.validated", "true");
        }
        action
    }

    /// Select the managed agent and check the identity its namespace requires.
    fn admit(&self, ctx: &mut HttpFilterContext<'_>) -> Result<(), FilterAction> {
        if self.config.managed {
            self.select_agent(ctx)?;
        }
        let namespace = ctx
            .get_metadata(wanaku_types::NAMESPACE_METADATA_KEY)
            .unwrap_or(&self.config.namespace);
        let group = ctx.get_metadata(VIRTUAL_NAMESPACE_METADATA_KEY);
        let operation = ctx.get_metadata("a2a.method").unwrap_or("discovery");
        if identity_missing(ctx, "a2a", operation, namespace, group) {
            return Err(FilterAction::Reject(unauthorized()));
        }
        Ok(())
    }

    fn select_agent(&self, ctx: &mut HttpFilterContext<'_>) -> Result<(), FilterAction> {
        let path = ctx.request.uri.path().to_owned();
        let (namespace, name, card, virtual_name) = agent_route(ctx, &path)?;
        let Some(endpoint) = ctx
            .extensions
            .get::<wanaku_infra::registry::RuntimeRegistry>()
            .and_then(|registry| registry.agent_endpoint(namespace, name, card))
        else {
            return Err(route_error(404, "A2A agent not found"));
        };
        let public_url = self.agent_public_url(ctx, virtual_name, namespace, name);
        ctx.set_metadata(wanaku_types::NAMESPACE_METADATA_KEY, namespace);
        ctx.set_metadata("wanaku.a2a.agent", name);
        ctx.set_metadata("wanaku.a2a.public_url", public_url);
        if card {
            ctx.set_metadata("wanaku.a2a.discovery", "true");
        }
        if let Some(entry) = ctx
            .extensions
            .get::<wanaku_infra::registry::RuntimeRegistry>()
            .and_then(|registry| registry.get_agent(namespace, name))
        {
            ctx.set_metadata("wanaku.a2a.upstream_url", entry.address);
        }
        ctx.upstream = Some(endpoint.upstream);
        ctx.rewritten_path = Some(endpoint.path);
        Ok(())
    }

    /// The public URL of a managed agent. A virtual namespace route also records the group.
    fn agent_public_url(
        &self,
        ctx: &mut HttpFilterContext<'_>,
        virtual_name: Option<&str>,
        namespace: &str,
        name: &str,
    ) -> String {
        let public_origin = self.config.public_url.trim_end_matches('/');
        match virtual_name {
            Some(group) => {
                ctx.set_metadata(VIRTUAL_NAMESPACE_METADATA_KEY, group);
                format!("{public_origin}/virtual-ns/{group}/a2a/{namespace}/{name}")
            }
            None => format!("{public_origin}/{namespace}/a2a/{name}"),
        }
    }

    fn handle_rpc_request(
        &self,
        ctx: &mut HttpFilterContext<'_>,
        body: Option<&Bytes>,
    ) -> FilterAction {
        let Some(request) = body.and_then(|body| serde_json::from_slice::<Value>(body).ok()) else {
            return rpc_error(&Value::Null, -32700, "Invalid JSON.");
        };
        let id = rpc_id(&request);
        let version = match request::Version::from_headers(&ctx.request.headers) {
            Ok(version) => version,
            Err((code, message)) => return rpc_error(&id, code, message),
        };
        ctx.set_metadata("wanaku.a2a.version", version.as_str());
        let method = ctx.get_metadata("a2a.method").unwrap_or_default();
        if let Err((code, message)) = request::validate_request(&request, method, version) {
            return rpc_error(&id, code, message);
        }
        if ctx.get_metadata("a2a.streaming") == Some("true") {
            return rpc_error(
                &id,
                streaming_error_code(version),
                "Streaming is not supported.",
            );
        }
        ctx.set_metadata(wanaku_filters::MCP_ID_KEY, id.to_string());
        if !self.config.managed {
            ctx.set_metadata(wanaku_types::NAMESPACE_METADATA_KEY, &self.config.namespace);
            ctx.set_metadata("wanaku.a2a.agent", &self.config.agent);
        }
        FilterAction::Continue
    }

    fn capture_static_upstream(&self, ctx: &mut HttpFilterContext<'_>) {
        if self.config.managed
            || ctx.get_metadata("wanaku.a2a.upstream_url").is_some()
            || ctx
                .rewritten_path
                .as_deref()
                .is_some_and(|path| path != ctx.request.uri.path())
        {
            return;
        }
        if let Some(upstream) = ctx.upstream.as_ref() {
            let authority = upstream
                .authority
                .as_ref()
                .and_then(|authority| authority.to_str().ok())
                .unwrap_or(&upstream.address);
            let scheme = if upstream.tls.is_some() {
                "https"
            } else {
                "http"
            };
            // With no discovery rewrite, the static JSON-RPC endpoint is POST /.
            ctx.set_metadata(
                "wanaku.a2a.upstream_url",
                format!("{scheme}://{authority}/"),
            );
        }
    }

    /// Rewrites a buffered upstream agent card so that it advertises the proxy.
    fn proxy_card(
        &self,
        ctx: &HttpFilterContext<'_>,
        buffered: &[u8],
    ) -> Result<Bytes, FilterError> {
        let mut card: Value = serde_json::from_slice(buffered)
            .map_err(|error| FilterError::from(error.to_string()))?;
        rewrite_card(
            &mut card,
            ctx.get_metadata("wanaku.a2a.public_url")
                .unwrap_or(&self.config.public_url),
            ctx.get_metadata("wanaku.a2a.upstream_url"),
        )?;
        if let (Some(_), Some(namespace), Some(agent), Some(object)) = (
            ctx.get_metadata(VIRTUAL_NAMESPACE_METADATA_KEY),
            ctx.get_metadata(wanaku_types::NAMESPACE_METADATA_KEY),
            ctx.get_metadata("wanaku.a2a.agent"),
            card.as_object_mut(),
        ) {
            object.insert(
                "name".to_owned(),
                Value::String(format!("{namespace}/{agent}")),
            );
        }
        Ok(Bytes::from(card.to_string()))
    }

    pub fn from_config(config: &serde_yaml::Value) -> Result<Box<dyn HttpFilter>, FilterError> {
        let mut config: Config = praxis_filter::parse_filter_config("wanaku_a2a", config)?;
        if config.managed {
            config.public_url = wanaku_types::config::ENV.a2a_public_url.clone();
        }
        let url: http::Uri = config
            .public_url
            .parse()
            .map_err(|_| FilterError::from("wanaku_a2a: invalid public_url"))?;
        if !matches!(url.scheme_str(), Some("http" | "https"))
            || url.authority().is_none()
            || url.path() != "/"
            || url.query().is_some()
            || config.agent.is_empty()
            || config.namespace.is_empty()
            || config.max_body_bytes == 0
        {
            return Err("wanaku_a2a: public_url must be an HTTP(S) origin; agent, namespace and body limit must be nonempty".into());
        }
        Ok(Box::new(Self { config }))
    }
}

fn managed_route(path: &str) -> Option<(&str, &str, bool)> {
    let suffix = path.strip_prefix('/')?;
    let (namespace, suffix) = suffix.split_once('/')?;
    let suffix = suffix.strip_prefix("a2a/")?;
    let (name, card) = match suffix.strip_suffix("/.well-known/agent-card.json") {
        Some(name) => (name, true),
        None => (suffix, false),
    };
    if wanaku_types::registry::validate_namespace_name(namespace).is_err()
        || wanaku_types::registry::validate_namespace_name(name).is_err()
    {
        return None;
    }
    Some((namespace, name, card))
}

fn route_error(status: u16, message: &str) -> FilterAction {
    let mut response = wanaku_filters::response::json_response(Bytes::from(
        serde_json::json!({"error": message}).to_string(),
    ));
    response.status = status;
    FilterAction::Reject(response)
}

pub(crate) fn is_supported_method(method: &str) -> bool {
    matches!(method, "SendMessage" | "GetTask" | "CancelTask")
}

fn rpc_error(id: &Value, code: i32, message: &str) -> FilterAction {
    wanaku_filters::response::json_rpc_error(id, code, message)
}

#[cfg(test)]
fn validate_legacy_request(request: &Value, method: &str) -> Result<(), (i32, &'static str)> {
    request::validate_request(request, method, request::Version::Legacy)
}

fn validate_response_headers(headers: &http::HeaderMap) -> Result<(), FilterError> {
    if headers
        .get(http::header::CONTENT_ENCODING)
        .is_some_and(|encoding| encoding != "identity")
    {
        return Err("compressed A2A upstream responses are not supported".into());
    }
    if headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(';')
                .next()
                .is_some_and(|media| media.trim().eq_ignore_ascii_case("text/event-stream"))
        })
    {
        return Err("streaming A2A upstream responses are not supported".into());
    }
    Ok(())
}

#[async_trait::async_trait]
impl HttpFilter for A2aFilter {
    fn name(&self) -> &'static str {
        "wanaku_a2a"
    }
    fn request_body_access(&self) -> BodyAccess {
        BodyAccess::ReadOnly
    }
    fn request_body_mode(&self) -> BodyMode {
        BodyMode::StreamBuffer {
            max_bytes: Some(self.config.max_body_bytes),
        }
    }
    fn response_body_access(&self) -> BodyAccess {
        BodyAccess::ReadWrite
    }
    fn response_body_mode(&self) -> BodyMode {
        BodyMode::Stream
    }

    async fn on_request(
        &self,
        ctx: &mut HttpFilterContext<'_>,
    ) -> Result<FilterAction, FilterError> {
        // Body callbacks run before request callbacks; defer genuine preflights to CORS.
        if is_cors_preflight(ctx.request) {
            return Ok(FilterAction::Continue);
        }
        let body = ctx.buffered_request_body.clone();
        Ok(self.handle_request(ctx, body.as_ref()))
    }

    async fn on_request_body(
        &self,
        ctx: &mut HttpFilterContext<'_>,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
    ) -> Result<FilterAction, FilterError> {
        if !end_of_stream || is_cors_preflight(ctx.request) {
            return Ok(FilterAction::Continue);
        }
        Ok(self.handle_request(ctx, body.as_ref()))
    }

    async fn on_response(
        &self,
        ctx: &mut HttpFilterContext<'_>,
    ) -> Result<FilterAction, FilterError> {
        let discovery = ctx.get_metadata("wanaku.a2a.discovery") == Some("true");
        let rewrite = discovery
            && ctx
                .response_header
                .as_ref()
                .is_some_and(|response| response.status.is_success());
        if let Some(response) = ctx.response_header.as_mut() {
            validate_response_headers(&response.headers)?;
            if response.status.is_redirection() {
                return Err("A2A upstream redirects are not supported".into());
            }
            if rewrite {
                response.headers.remove(http::header::CONTENT_LENGTH);
                response.headers.remove(http::header::ETAG);
            }
        }
        if rewrite {
            self.capture_static_upstream(ctx);
            ctx.insert_filter_state(DiscoveryBody(BytesMut::new()));
        }
        Ok(FilterAction::Continue)
    }

    fn on_response_body(
        &self,
        ctx: &mut HttpFilterContext<'_>,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
    ) -> Result<FilterAction, FilterError> {
        if ctx.get_metadata("wanaku.a2a.discovery") != Some("true") {
            return Ok(FilterAction::Continue);
        }
        if ctx.get_filter_state::<DiscoveryBody>().is_none() {
            return Ok(FilterAction::Continue);
        }
        let state = ctx
            .get_filter_state_mut::<DiscoveryBody>()
            .ok_or_else(|| FilterError::from("missing agent card response state"))?;
        let chunk = body.take().unwrap_or_default();
        if chunk.len() > self.config.max_body_bytes.saturating_sub(state.0.len()) {
            return Err("upstream agent card exceeds the body limit".into());
        }
        state.0.extend_from_slice(&chunk);
        if !end_of_stream {
            return Ok(FilterAction::Continue);
        }
        let buffered = state.0.split().freeze();
        *body = Some(self.proxy_card(ctx, &buffered)?);
        Ok(FilterAction::Continue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use praxis_protocol::http::pingora::context::PingoraRequestCtx;

    #[test]
    fn managed_route_requires_namespace_first_and_exact_agent_path() {
        assert_eq!(
            managed_route("/blue/a2a/worker"),
            Some(("blue", "worker", false))
        );
        assert_eq!(
            managed_route("/blue/a2a/worker/.well-known/agent-card.json"),
            Some(("blue", "worker", true))
        );
        for path in [
            "/a2a/blue/worker",
            "/a2a/blue/worker/.well-known/agent-card.json",
            "/blue/a2a/worker/extra",
            "/blue/a2a/",
            "/blue/mcp/worker",
        ] {
            assert_eq!(managed_route(path), None, "{path}");
        }
    }

    fn test_pipeline() -> praxis_filter::FilterPipeline {
        let registry = praxis_filter::FilterRegistry::with_builtins();
        praxis_filter::FilterPipeline::build(&mut [], &registry).expect("pipeline")
    }

    fn http_request(method: http::Method, uri: &str) -> praxis_filter::Request {
        praxis_filter::Request {
            method,
            uri: uri.parse().expect("uri"),
            headers: http::HeaderMap::new(),
        }
    }

    fn ok_response() -> praxis_filter::Response {
        praxis_filter::Response {
            status: http::StatusCode::OK,
            headers: http::HeaderMap::new(),
        }
    }

    /// The rewritten card in a response body.
    fn card(body: Option<&Bytes>) -> Value {
        serde_json::from_slice(body.expect("rewritten card")).expect("JSON card")
    }

    fn cors_filter() -> Box<dyn HttpFilter> {
        praxis_filter::builtins::http::CorsFilter::from_config(
            &serde_yaml::from_str(
                r#"allow_origins: ["https://ui.example"]
allow_methods: ["POST"]
allow_headers: ["Content-Type"]
disallowed_origin_mode: reject"#,
            )
            .expect("CORS config"),
        )
        .expect("CORS filter")
    }

    /// A CORS preflight for a POST with a content type from an origin.
    fn preflight_request(origin: &str) -> praxis_filter::Request {
        let mut request = http_request(http::Method::OPTIONS, "/blue/a2a/worker");
        let headers = &mut request.headers;
        headers.insert(http::header::ORIGIN, origin.parse().expect("origin"));
        headers.insert(
            http::header::ACCESS_CONTROL_REQUEST_METHOD,
            "POST".parse().expect("method"),
        );
        headers.insert(
            http::header::ACCESS_CONTROL_REQUEST_HEADERS,
            "content-type".parse().expect("headers"),
        );
        request
    }

    /// The allowed origin of a CORS preflight answer, or `None` when CORS lets it through.
    fn preflight_answer(action: FilterAction) -> Option<(u16, Option<String>)> {
        let FilterAction::Reject(response) = action else {
            return None;
        };
        let allowed_origin = response
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("access-control-allow-origin"))
            .map(|(_, value)| value.clone());
        Some((response.status, allowed_origin))
    }

    fn test_filter(managed: bool) -> A2aFilter {
        A2aFilter {
            config: Config {
                public_url: "https://proxy.example/".to_owned(),
                managed,
                agent: default_agent(),
                namespace: default_namespace(),
                max_body_bytes: default_limit(),
            },
        }
    }

    #[tokio::test]
    async fn preflight_body_callbacks_defer_to_cors_validation() {
        let pipeline = test_pipeline();
        let cors = cors_filter();
        for managed in [false, true] {
            for (origin, status) in [("https://ui.example", 204), ("https://other.example", 403)] {
                let request = preflight_request(origin);
                let mut protocol =
                    praxis_protocol::http::pingora::context::PingoraRequestCtx::default();
                let mut ctx = protocol.build_filter_context(&pipeline, &request, None);
                let filter = test_filter(managed);
                // Empty-body callbacks happen before CorsFilter::on_request.
                assert!(matches!(
                    filter
                        .on_request_body(&mut ctx, &mut Some(Bytes::new()), true)
                        .await
                        .expect("body callback"),
                    FilterAction::Continue
                ));
                assert!(matches!(
                    filter.on_request(&mut ctx).await.expect("request callback"),
                    FilterAction::Continue
                ));
                assert!(ctx.upstream.is_none());
                assert_eq!(ctx.get_metadata("wanaku.a2a.validated"), None);
                let action = cors.on_request(&mut ctx).await.expect("preflight");
                let (answer_status, allowed_origin) =
                    preflight_answer(action).expect("CORS must answer the preflight");
                assert_eq!(answer_status, status);
                assert_eq!(allowed_origin.as_deref(), (status == 204).then_some(origin));
            }
        }
    }

    #[tokio::test]
    async fn ordinary_options_requests_still_fail_a2a_validation() {
        let pipeline = test_pipeline();
        for managed in [false, true] {
            for header in [
                None,
                Some(http::header::ORIGIN),
                Some(http::header::ACCESS_CONTROL_REQUEST_METHOD),
            ] {
                let mut headers = http::HeaderMap::new();
                if let Some(header) = header {
                    headers.insert(header, "POST".parse().expect("header"));
                }
                let request = praxis_filter::Request {
                    method: http::Method::OPTIONS,
                    uri: http::Uri::from_static("/blue/a2a/worker"),
                    headers,
                };
                let mut protocol =
                    praxis_protocol::http::pingora::context::PingoraRequestCtx::default();
                let mut ctx = protocol.build_filter_context(&pipeline, &request, None);
                assert!(matches!(
                    test_filter(managed)
                        .on_request_body(&mut ctx, &mut Some(Bytes::new()), true)
                        .await
                        .expect("body callback"),
                    FilterAction::Reject(_)
                ));
            }
        }
    }

    #[tokio::test]
    async fn rpc_redirects_are_rejected_before_a_client_can_follow_them() {
        let pipeline = test_pipeline();
        let request = http_request(http::Method::POST, "/");
        let mut protocol = praxis_protocol::http::pingora::context::PingoraRequestCtx::default();
        let mut response = praxis_filter::Response {
            status: http::StatusCode::TEMPORARY_REDIRECT,
            headers: http::HeaderMap::new(),
        };
        response.headers.insert(
            http::header::LOCATION,
            http::HeaderValue::from_static("https://backend.example/rpc"),
        );
        let mut ctx = protocol.build_filter_context(&pipeline, &request, Some(&mut response));
        assert!(test_filter(false).on_response(&mut ctx).await.is_err());
    }

    /// Runs `check` on a filter context for a request, with the agent registry installed.
    fn with_agent_context<T>(
        method: http::Method,
        path: &str,
        registry: &wanaku_infra::registry::RuntimeRegistry,
        check: impl FnOnce(&mut HttpFilterContext<'_>) -> T,
    ) -> T {
        let pipeline = test_pipeline();
        let request = http_request(method, path);
        let mut protocol = praxis_protocol::http::pingora::context::PingoraRequestCtx::default();
        let mut ctx = protocol.build_filter_context(&pipeline, &request, None);
        ctx.extensions.insert(registry.clone());
        check(&mut ctx)
    }

    /// Workers in kafka, flink and outside; the integration namespace groups kafka and flink.
    fn virtual_registry() -> Result<wanaku_infra::registry::RuntimeRegistry, FilterError> {
        let registry = wanaku_infra::registry::RuntimeRegistry::new();
        for namespace in ["kafka", "flink", "outside"] {
            let agent = serde_json::from_value(
                serde_json::json!({"name":"worker", "namespace":namespace, "address":format!("http://{namespace}.example/rpc")}),
            )?;
            assert!(registry.save_agent(agent, false)?);
        }
        registry.try_register_namespace(serde_json::from_value(
            serde_json::json!({"name":"integration", "members":["kafka", "flink"]}),
        )?)?;
        Ok(registry)
    }

    fn assert_virtual_dispatch(
        filter: &A2aFilter,
        registry: &wanaku_infra::registry::RuntimeRegistry,
    ) {
        for (path, allowed) in [
            ("/virtual-ns/integration/a2a/kafka/worker", true),
            ("/virtual-ns/integration/a2a/outside/worker", false),
            ("/virtual-ns/missing/a2a/kafka/worker", false),
        ] {
            with_agent_context(http::Method::POST, path, registry, |ctx| {
                assert_eq!(filter.select_agent(ctx).is_ok(), allowed);
                if allowed {
                    assert_eq!(
                        ctx.get_metadata(wanaku_types::NAMESPACE_METADATA_KEY),
                        Some("kafka")
                    );
                    assert_eq!(
                        ctx.get_metadata(VIRTUAL_NAMESPACE_METADATA_KEY),
                        Some("integration")
                    );
                    assert_eq!(ctx.rewritten_path.as_deref(), Some("/rpc"));
                    assert_eq!(
                        ctx.upstream.as_ref().map(|upstream| &*upstream.address),
                        Some("kafka.example:80")
                    );
                }
            });
        }
    }

    /// The card of the kafka worker served through the integration virtual namespace.
    fn virtual_card(
        filter: &A2aFilter,
        registry: &wanaku_infra::registry::RuntimeRegistry,
    ) -> Result<Value, FilterError> {
        let path = "/virtual-ns/integration/a2a/kafka/worker/.well-known/agent-card.json";
        with_agent_context(http::Method::GET, path, registry, |ctx| {
            assert!(filter.select_agent(ctx).is_ok());
            ctx.current_filter_id = Some(0);
            ctx.insert_filter_state(DiscoveryBody(BytesMut::new()));
            let mut body = Some(Bytes::from_static(
                br#"{"name":"worker","protocolVersion":"0.3.0","url":"http://kafka.example/rpc"}"#,
            ));
            assert!(matches!(
                filter.on_response_body(ctx, &mut body, true)?,
                FilterAction::Continue
            ));
            Ok(serde_json::from_slice(&body.unwrap_or_default())?)
        })
    }

    #[tokio::test]
    async fn virtual_agents_are_qualified_and_dispatch_only_to_members() -> Result<(), FilterError>
    {
        let registry = virtual_registry()?;
        let filter = test_filter(true);
        let action = with_agent_context(
            http::Method::GET,
            "/virtual-ns/integration/a2a",
            &registry,
            |ctx| filter.handle_request(ctx, None),
        );
        assert!(matches!(action, FilterAction::Reject(_)));
        if let FilterAction::Reject(response) = action {
            let data: Value = serde_json::from_slice(&response.body.unwrap_or_default())?;
            assert_eq!(data["agents"].as_array().map(Vec::len), Some(2));
            assert_eq!(data["agents"][0]["name"], "flink/worker");
            assert_eq!(
                data["agents"][1]["url"],
                "https://proxy.example/virtual-ns/integration/a2a/kafka/worker"
            );
        }
        assert_virtual_dispatch(&filter, &registry);
        let card = virtual_card(&filter, &registry)?;
        assert_eq!(card["name"], "kafka/worker");
        assert_eq!(
            card["url"],
            "https://proxy.example/virtual-ns/integration/a2a/kafka/worker"
        );
        assert!(registry.remove_agent("kafka", "worker"));
        assert_eq!(registry.list_virtual_agents("integration").len(), 1);
        Ok(())
    }

    /// The upstream address and rewritten path that a context selected.
    fn selected_upstream(ctx: &HttpFilterContext<'_>) -> (String, Option<String>) {
        let address = ctx.upstream.as_ref().expect("upstream").address.to_string();
        (address, ctx.rewritten_path.clone())
    }

    #[tokio::test]
    async fn managed_routes_select_the_current_agent_with_namespace_isolation() {
        let registry = wanaku_infra::registry::RuntimeRegistry::new();
        let default: wanaku_types::agents::AgentEntry =
            serde_json::from_str(r#"{"name":"worker","address":"http://default.example/rpc"}"#)
                .expect("default agent");
        assert!(registry.save_agent(default, false).expect("create default"));
        let mut blue: wanaku_types::agents::AgentEntry = serde_json::from_str(r#"{"name":"worker","namespace":"blue","address":"http://blue.example/rpc","cardAddress":"https://cards.example/blue.json"}"#).expect("blue agent");
        let saved = registry.save_agent(blue.clone(), false);
        assert!(saved.expect("create blue"));
        let filter = test_filter(true);
        with_agent_context(http::Method::POST, "/blue/a2a/worker", &registry, |ctx| {
            assert!(filter.select_agent(ctx).is_ok());
            let expected = ("blue.example:80".to_owned(), Some("/rpc".to_owned()));
            assert_eq!(selected_upstream(ctx), expected);
            let namespace = ctx.get_metadata(wanaku_types::NAMESPACE_METADATA_KEY);
            assert_eq!(namespace, Some("blue"));
            assert_eq!(
                ctx.get_metadata("wanaku.a2a.public_url"),
                Some("https://proxy.example/blue/a2a/worker")
            );
            blue.address = "http://updated.example/new-rpc".to_owned();
            assert!(registry.save_agent(blue, true).expect("update"));
            assert!(filter.select_agent(ctx).is_ok());
            let expected = ("updated.example:80".to_owned(), Some("/new-rpc".to_owned()));
            assert_eq!(selected_upstream(ctx), expected);
            assert!(registry.remove_agent("blue", "worker"));
            assert!(filter.select_agent(ctx).is_err());
        });
        assert!(registry.get_agent("default", "worker").is_some());
    }

    fn assert_continues(result: Result<FilterAction, FilterError>) {
        assert!(matches!(
            result.expect("filter callback"),
            FilterAction::Continue
        ));
    }

    /// Feeds one response body chunk and returns what the filter sends on.
    fn feed_chunk(
        filter: &A2aFilter,
        ctx: &mut HttpFilterContext<'_>,
        chunk: impl Into<Bytes>,
        end_of_stream: bool,
    ) -> Option<Bytes> {
        let mut body = Some(chunk.into());
        assert_continues(filter.on_response_body(ctx, &mut body, end_of_stream));
        body
    }

    #[tokio::test]
    async fn discovery_rewrites_split_body_without_response_headers_in_body_context() {
        let pipeline = test_pipeline();
        let request = http_request(http::Method::GET, "/.well-known/agent-card.json");
        let mut protocol_ctx =
            praxis_protocol::http::pingora::context::PingoraRequestCtx::default();
        let mut response = ok_response();
        response.headers.insert(
            http::header::CONTENT_LENGTH,
            http::HeaderValue::from_static("999"),
        );
        let mut ctx = protocol_ctx.build_filter_context(&pipeline, &request, Some(&mut response));
        ctx.current_filter_id = Some(0);
        let filter = test_filter(false);
        assert_continues(filter.on_request(&mut ctx).await);
        assert_continues(filter.on_response(&mut ctx).await);
        let header = ctx.response_header.as_ref().expect("header phase");
        assert!(header.headers.get(http::header::CONTENT_LENGTH).is_none());
        // Praxis body callbacks have no response header; state must carry eligibility.
        ctx.response_header = None;
        let first = feed_chunk(
            &filter,
            &mut ctx,
            r#"{"protocolVersion":"0.3.0","url":"#,
            false,
        );
        assert!(first.is_none(), "do not send the unmodified partial card");
        let rest = r#""http://backend/","capabilities":{"streaming":true}}"#;
        let second = feed_chunk(&filter, &mut ctx, rest, true);
        let card = card(second.as_ref());
        assert_eq!(card["url"], "https://proxy.example/");
        assert_eq!(card["capabilities"]["streaming"], false);
    }

    #[tokio::test]
    async fn v1_request_keeps_original_body_and_sets_effective_version() {
        let pipeline = test_pipeline();
        let mut headers = http::HeaderMap::new();
        headers.insert("a2a-version", http::HeaderValue::from_static("1.0"));
        let request = praxis_filter::Request {
            method: http::Method::POST,
            uri: http::Uri::from_static("/"),
            headers,
        };
        let mut protocol = praxis_protocol::http::pingora::context::PingoraRequestCtx::default();
        let mut ctx = protocol.build_filter_context(&pipeline, &request, None);
        ctx.set_metadata("a2a.method", "SendMessage");
        let body = Bytes::from_static(br#"{"jsonrpc":"2.0","id":1,"method":"SendMessage","params":{"message":{"messageId":"message","role":"ROLE_USER","parts":[{"text":"hello"}]}}}"#);
        assert!(matches!(
            test_filter(false).handle_rpc_request(&mut ctx, Some(&body)),
            FilterAction::Continue
        ));
        assert_eq!(ctx.get_metadata("wanaku.a2a.version"), Some("1.0"));
        assert_eq!(
            ctx.request.headers.get("a2a-version").expect("header"),
            "1.0"
        );
        assert_eq!(ctx.get_metadata("wanaku.a2a.agent"), Some("a2a"));
    }

    fn backend_agents() -> wanaku_infra::registry::RuntimeRegistry {
        let agents = wanaku_infra::registry::RuntimeRegistry::new();
        let entry: wanaku_types::agents::AgentEntry = serde_json::from_value(
            serde_json::json!({"name":"backend", "address":"https://backend.example/"}),
        )
        .expect("entry");
        agents.save_agent(entry, false).expect("save agent");
        agents
    }

    /// Selects the backend upstream, with or without its authority override, for the A2A filter.
    fn select_backend(
        ctx: &mut HttpFilterContext<'_>,
        agents: &wanaku_infra::registry::RuntimeRegistry,
        authority_override: bool,
    ) {
        let mut upstream = agents
            .agent_endpoint("default", "backend", false)
            .expect("endpoint")
            .upstream;
        if !authority_override {
            upstream.authority = None;
        }
        ctx.upstream = Some(upstream);
        ctx.current_filter_id = Some(0);
    }

    /// The upstream URL that a static discovery request records.
    const fn expected_upstream_url(
        authority_override: bool,
        rewrite_discovery: bool,
    ) -> Option<&'static str> {
        match (rewrite_discovery, authority_override) {
            (true, _) => None,
            (false, true) => Some("https://backend.example/"),
            (false, false) => Some("https://backend.example:443/"),
        }
    }

    /// Checks the end of a 1.0 card: a compatible interface is proxied, others fail.
    fn assert_v1_card_end(filter: &A2aFilter, ctx: &mut HttpFilterContext<'_>, compatible: bool) {
        let mut last = Some(Bytes::from_static(br#""extendedAgentCard":true}}"#));
        let action = filter.on_response_body(ctx, &mut last, true);
        if compatible {
            assert_continues(action);
            let card = card(last.as_ref());
            assert_eq!(
                card["supportedInterfaces"][0]["url"],
                "https://proxy.example/"
            );
            assert_eq!(card["supportedInterfaces"][0]["tenant"], "blue");
            assert_eq!(card["capabilities"]["extendedAgentCard"], false);
        } else {
            assert!(
                action.is_err(),
                "do not advertise a JSON-RPC path this pipeline cannot serve"
            );
        }
    }

    #[tokio::test]
    async fn static_v1_discovery_uses_selected_upstream_root_for_interface_matching() {
        let agents = backend_agents();
        let pipeline = test_pipeline();
        let request = http_request(http::Method::GET, "/.well-known/agent-card.json");
        let filter = test_filter(false);
        for (upstream_path, compatible, authority_override, rewrite_discovery) in [
            ("/", true, true, false),
            ("/", true, false, false),
            ("/rpc", false, true, false),
            ("/", false, true, true),
        ] {
            let mut protocol = PingoraRequestCtx::default();
            let mut response = ok_response();
            let mut ctx = protocol.build_filter_context(&pipeline, &request, Some(&mut response));
            select_backend(&mut ctx, &agents, authority_override);
            if rewrite_discovery {
                ctx.rewritten_path = Some("/rpc/.well-known/agent-card.json".to_owned());
            }
            assert_continues(filter.on_request(&mut ctx).await);
            assert_continues(filter.on_response(&mut ctx).await);
            assert_eq!(
                ctx.get_metadata("wanaku.a2a.upstream_url"),
                expected_upstream_url(authority_override, rewrite_discovery)
            );
            ctx.response_header = None;
            let first = format!(
                r#"{{"supportedInterfaces":[{{"url":"https://backend.example{upstream_path}","protocolBinding":"JSONRPC","protocolVersion":"1.0","tenant":"blue"}}],"capabilities":{{"#
            );
            assert!(feed_chunk(&filter, &mut ctx, first, false).is_none());
            assert_v1_card_end(&filter, &mut ctx, compatible);
        }
    }

    fn request(method: &str, params: &Value) -> Value {
        serde_json::json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params})
    }

    #[test]
    fn basic_operations_require_valid_parameters() {
        let message = serde_json::json!({"message": {"messageId": "m1", "role": "user", "parts": [{"kind": "text", "text": "hello"}]}});
        assert!(validate_legacy_request(&request("message/send", &message), "SendMessage").is_ok());
        for method in ["GetTask", "CancelTask"] {
            assert!(
                validate_legacy_request(&request(method, &serde_json::json!({"id": "t1"})), method)
                    .is_ok()
            );
            for params in [
                serde_json::json!({}),
                serde_json::json!({"id": ""}),
                serde_json::json!({"id": 7}),
            ] {
                assert_eq!(
                    validate_legacy_request(&request(method, &params), method)
                        .expect_err("invalid task id")
                        .0,
                    -32602
                );
            }
        }
        assert!(
            validate_legacy_request(
                &request("SendMessage", &serde_json::json!({"message": {}})),
                "SendMessage"
            )
            .is_err()
        );
    }

    #[test]
    fn unsupported_operations_are_rejected() {
        for method in [
            "SendStreamingMessage",
            "SubscribeToTask",
            "ListTasks",
            "GetExtendedAgentCard",
            "CreateTaskPushNotificationConfig",
            "unknown",
        ] {
            assert_eq!(
                validate_legacy_request(&request(method, &serde_json::json!({})), method)
                    .expect_err("unsupported method")
                    .0,
                -32601
            );
        }
    }

    #[test]
    fn hidden_streaming_and_push_configuration_are_rejected() {
        for configuration in [
            serde_json::json!({"stream": true}),
            serde_json::json!({"streaming": true}),
            serde_json::json!({"pushNotificationConfig": {}}),
        ] {
            let params = serde_json::json!({"configuration": configuration, "message": {"messageId": "m1", "role": "user", "parts": [{"kind": "text", "text": "hello"}]}});
            assert_eq!(
                validate_legacy_request(&request("SendMessage", &params), "SendMessage")
                    .expect_err("unsupported configuration")
                    .0,
                -32602
            );
        }
        assert_eq!(
            validate_legacy_request(&Value::Null, "SendMessage")
                .expect_err("invalid envelope")
                .0,
            -32600
        );
    }

    #[test]
    fn discovery_exposes_only_the_governed_proxy_binding() {
        let mut card = serde_json::json!({"protocolVersion": "0.3.0", "url": "http://backend/", "additionalInterfaces": [{"url": "http://bypass/"}], "signatures": [{"signature": "invalid-after-rewrite"}], "capabilities": {"streaming": true, "pushNotifications": true}, "supportsAuthenticatedExtendedCard": true});
        rewrite_card(&mut card, "https://proxy.example/", None).expect("valid card");
        assert_eq!(card["url"], "https://proxy.example/");
        assert_eq!(card["capabilities"]["streaming"], false);
        assert_eq!(card["capabilities"]["pushNotifications"], false);
        assert_eq!(card["supportsAuthenticatedExtendedCard"], false);
        assert!(card.get("additionalInterfaces").is_none());
        assert!(card.get("signatures").is_none());
        card["protocolVersion"] = serde_json::json!("2.0.0");
        assert!(rewrite_card(&mut card, "https://proxy.example/", None).is_err());
    }

    #[test]
    fn configuration_requires_a_proxy_origin() {
        for public_url in [
            "ftp://proxy.example/",
            "/relative",
            "http://proxy.example/rpc",
            "http://proxy.example/?x=1",
        ] {
            let config = serde_yaml::to_value(serde_json::json!({"public_url": public_url}))
                .expect("yaml config");
            assert!(A2aFilter::from_config(&config).is_err());
        }
        let config =
            serde_yaml::to_value(serde_json::json!({"public_url": "https://proxy.example/"}))
                .expect("yaml config");
        assert!(A2aFilter::from_config(&config).is_ok());
    }
}
