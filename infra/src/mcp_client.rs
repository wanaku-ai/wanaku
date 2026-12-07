use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use futures::stream::BoxStream;
use http::{HeaderName, HeaderValue, StatusCode};
use rmcp::{
    ServiceError, ServiceExt as _,
    model::{
        CallToolRequestParams, ClientConfig, ClientJsonRpcMessage, ClientRequest, ErrorCode,
        GetPromptRequestParams, PaginatedRequestParams, ProtocolVersion, ReadResourceRequestParams,
    },
    service::ClientInitializeError,
    transport::{
        StreamableHttpClientTransport,
        streamable_http_client::{
            AuthRequiredError, InsufficientScopeError, SseError, StreamableHttpClient,
            StreamableHttpClientTransportConfig, StreamableHttpError, StreamableHttpPostResponse,
            StreamableHttpResponseLimits,
        },
    },
};
use serde_json::Value;
use sse_stream::Sse;
use tokio_util::task::AbortOnDropHandle;

use crate::registry::ForwardAdmission;
use wanaku_types::registry::McpServerInfo;

const TIMEOUT: Duration = Duration::from_secs(30);
const MAX_TOOLS: usize = 500;
const MAX_RESOURCES: usize = 500;
const MAX_RESOURCE_TEMPLATES: usize = 500;
const MAX_PROMPTS: usize = 500;

#[derive(Debug, thiserror::Error)]
pub enum McpClientError {
    #[error("forward was deleted before tool dispatch")]
    ForwardDeleted,

    #[error("failed to connect to MCP server at {url}: {message}")]
    Connection { url: String, message: String },

    #[error("MCP server at {url} requires authentication (HTTP 401)")]
    AuthRequired { url: String },

    #[error("MCP server at {url} rejected the credential: insufficient scope (HTTP 403)")]
    InsufficientScope { url: String },

    #[error("MCP operation timed out for {url}")]
    Timeout { url: String },

    #[error("tools/list failed for {url}: {message}")]
    ListTools { url: String, message: String },

    #[error("tools/call failed for {url}, tool={tool_name}: {message}")]
    CallTool {
        url: String,
        tool_name: String,
        message: String,
    },

    #[error("resources/list failed for {url}: {message}")]
    ListResources { url: String, message: String },

    #[error("resources/templates/list failed for {url}: {message}")]
    ListResourceTemplates { url: String, message: String },

    #[error("resources/read failed for {url}, uri={resource_uri}: {message}")]
    ReadResource {
        url: String,
        resource_uri: String,
        message: String,
    },

    #[error("prompts/list failed for {url}: {message}")]
    ListPrompts { url: String, message: String },

    #[error("prompts/get failed for {url}, prompt={prompt_name}: {message}")]
    GetPrompt {
        url: String,
        prompt_name: String,
        message: String,
    },
}

impl McpClientError {
    /// Classify transport failures without parsing their display messages.
    #[must_use]
    pub const fn host_kind(&self) -> wanaku_types::wasm::HostErrorKind {
        use wanaku_types::wasm::HostErrorKind;
        match self {
            Self::Timeout { .. } => HostErrorKind::Timeout,
            Self::Connection { .. } | Self::ForwardDeleted => HostErrorKind::Unavailable,
            Self::AuthRequired { .. } | Self::InsufficientScope { .. } => HostErrorKind::Denied,
            _ => HostErrorKind::Protocol,
        }
    }
}

/// rmcp's default protocol version (`2026-07-28`) drops the `initialize`
/// handshake. Pin the newest version that keeps it, so upstream servers that
/// only speak the session-based protocol still negotiate correctly.
fn client_config() -> ClientConfig {
    ClientConfig::default().with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
}

/// Map a failed client handshake to an error. An HTTP 401 or 403 from the
/// upstream becomes a typed authentication error instead of an opaque
/// transport message.
fn connect_error(url: &str, error: &ClientInitializeError) -> McpClientError {
    if let ClientInitializeError::TransportError { error, .. } = error {
        let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
        while let Some(e) = current {
            if e.is::<AuthRequiredError>() {
                return McpClientError::AuthRequired {
                    url: url.to_owned(),
                };
            }
            if e.is::<InsufficientScopeError>() {
                return McpClientError::InsufficientScope {
                    url: url.to_owned(),
                };
            }
            current = e.source();
        }
    }
    McpClientError::Connection {
        url: url.to_owned(),
        message: error.to_string(),
    }
}

fn build_transport(url: &str) -> impl rmcp::transport::Transport<rmcp::RoleClient> + use<> {
    build_transport_with_headers(url, HashMap::new())
}

fn build_transport_with_headers(
    url: &str,
    headers: HashMap<HeaderName, HeaderValue>,
) -> impl rmcp::transport::Transport<rmcp::RoleClient> + use<> {
    StreamableHttpClientTransport::from_config(transport_config(url, headers))
}

fn transport_config(
    url: &str,
    headers: HashMap<HeaderName, HeaderValue>,
) -> StreamableHttpClientTransportConfig {
    StreamableHttpClientTransportConfig::with_uri(url).custom_headers(headers)
}

/// Connect to the MCP server at `url` for a listing call.
async fn connect(
    url: &str,
) -> Result<rmcp::service::RunningService<rmcp::RoleClient, ClientConfig>, McpClientError> {
    tokio::time::timeout(
        TIMEOUT,
        Box::pin(client_config().serve(build_transport(url))),
    )
    .await
    .map_err(|_| McpClientError::Timeout {
        url: url.to_owned(),
    })?
    .map_err(|e| connect_error(url, &e))
}

/// Read up to `max_items` items of one paginated listing, over at most 100
/// pages. `error` builds the error for a failed page or an item that does not
/// serialize.
async fn collect_pages<T, F, Fut>(
    url: &str,
    max_items: usize,
    error: fn(String, String) -> McpClientError,
    fetch: F,
) -> Result<Vec<Value>, McpClientError>
where
    T: serde::Serialize,
    F: Fn(PaginatedRequestParams) -> Fut,
    Fut: Future<Output = Result<(Vec<T>, Option<String>), ServiceError>>,
{
    let mut items = Vec::new();
    let mut cursor = None;

    for _ in 0..100 {
        let params = PaginatedRequestParams::default().with_cursor(cursor);
        let (page, next_cursor) = tokio::time::timeout(TIMEOUT, Box::pin(fetch(params)))
            .await
            .map_err(|_| McpClientError::Timeout {
                url: url.to_owned(),
            })?
            .map_err(|e| error(url.to_owned(), e.to_string()))?;

        items.extend(page);

        if items.len() >= max_items {
            items.truncate(max_items);
            break;
        }

        match next_cursor {
            Some(next) if !next.is_empty() => cursor = Some(next),
            _ => break,
        }
    }

    items
        .into_iter()
        .map(|item| serde_json::to_value(item).map_err(|e| error(url.to_owned(), e.to_string())))
        .collect()
}

pub async fn list_tools(url: &str) -> Result<Vec<Value>, McpClientError> {
    let client = connect(url).await?;
    tracing::debug!("connected to MCP server for tools/list");

    let client = &*client;
    let error = |url, message| McpClientError::ListTools { url, message };
    let tools = collect_pages(url, MAX_TOOLS, error, |params| async move {
        let page = Box::pin(client.list_tools(Some(params))).await?;
        Ok((page.tools, page.next_cursor))
    })
    .await?;

    tracing::debug!(tool_count = tools.len(), "discovered tools from MCP server");
    Ok(tools)
}

#[derive(Debug, Clone)]
pub struct CallToolResponse {
    /// Complete supported MCP result, including content, metadata and structured data.
    pub result: Value,
    pub is_error: bool,
}

/// The inputs for one forwarded tool call.
pub struct ToolInvocation<'a> {
    pub address: &'a str,
    pub tool_name: &'a str,
    pub arguments: Value,
    pub headers: HashMap<HeaderName, HeaderValue>,
    pub admission: &'a ForwardAdmission,
    pub trace_meta: serde_json::Map<String, Value>,
}

/// Transport data for a forwarded resource or prompt request.
#[derive(Default)]
pub struct ForwardRequest {
    pub headers: HashMap<HeaderName, HeaderValue>,
    pub trace_meta: serde_json::Map<String, Value>,
}

fn trace_meta(values: serde_json::Map<String, Value>) -> Option<rmcp::model::RequestMetaObject> {
    (!values.is_empty()).then(|| rmcp::model::RequestMetaObject(rmcp::model::MetaObject(values)))
}

/// The invocation contract for forwarded MCP operations.
///
/// The terminal `tools/call`, `resources/read` and `prompts/get` filters use
/// this contract to reach the upstream MCP server. The production adapter is
/// [`RmcpInvoker`]. Tests supply a fake through the request extensions. The
/// contract uses only `serde_json` and `http` types, so rmcp types stay behind
/// the adapter. Discovery and listing calls are not part of this contract.
#[async_trait::async_trait]
pub trait McpInvoker: Send + Sync {
    /// Check admission immediately before dispatching the tool request.
    async fn call_tool(
        &self,
        request: ToolInvocation<'_>,
    ) -> Result<CallToolResponse, McpClientError>;

    /// Read `resource_uri` from the MCP server at `address`.
    async fn read_resource(
        &self,
        address: &str,
        resource_uri: &str,
        request: ForwardRequest,
    ) -> Result<Value, McpClientError>;

    /// Get `prompt_name` from the MCP server at `address`.
    async fn get_prompt(
        &self,
        address: &str,
        prompt_name: &str,
        arguments: Option<serde_json::Map<String, Value>>,
        request: ForwardRequest,
    ) -> Result<Value, McpClientError>;
}

/// The production [`McpInvoker`]: one rmcp streamable HTTP session per call.
#[derive(Debug, Clone, Copy, Default)]
pub struct RmcpInvoker;

#[async_trait::async_trait]
impl McpInvoker for RmcpInvoker {
    async fn call_tool(
        &self,
        request: ToolInvocation<'_>,
    ) -> Result<CallToolResponse, McpClientError> {
        Box::pin(call_tool(request)).await
    }

    async fn read_resource(
        &self,
        address: &str,
        resource_uri: &str,
        request: ForwardRequest,
    ) -> Result<Value, McpClientError> {
        Box::pin(read_resource(address, resource_uri, request)).await
    }

    async fn get_prompt(
        &self,
        address: &str,
        prompt_name: &str,
        arguments: Option<serde_json::Map<String, Value>>,
        request: ForwardRequest,
    ) -> Result<Value, McpClientError> {
        Box::pin(get_prompt(address, prompt_name, arguments, request)).await
    }
}

/// Gate tool POSTs after the MCP worker has dequeued them.
#[derive(Clone)]
struct ToolHttpClient {
    inner: rmcp_http::Client,
    admission: ForwardAdmission,
}

impl StreamableHttpClient for ToolHttpClient {
    type Error = rmcp_http::Error;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        self.post_message_with_response_limits(
            uri,
            message,
            session_id,
            auth_header,
            headers,
            StreamableHttpResponseLimits::default(),
        )
        .await
    }

    async fn post_message_with_response_limits(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
        limits: StreamableHttpResponseLimits,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        let is_tool_call = matches!(
            &message,
            ClientJsonRpcMessage::Request(request)
                if matches!(request.request, ClientRequest::CallToolRequest(_))
        );
        let client = self.inner.clone();
        let post = async move {
            client
                .post_message_with_response_limits(
                    uri,
                    message,
                    session_id,
                    auth_header,
                    headers,
                    limits,
                )
                .await
        };
        if is_tool_call {
            // Spawning submits the POST for execution while the gate is held.
            // The HTTP operation runs independently of the gate after submission.
            let task = self
                .admission
                .while_open(|| tokio::spawn(post))
                .map_err(std::io::Error::other)?;
            AbortOnDropHandle::new(task).await?
        } else {
            post.await
        }
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        auth_header: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), StreamableHttpError<Self::Error>> {
        self.inner
            .delete_session(uri, session_id, auth_header, headers)
            .await
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<BoxStream<'static, Result<Sse, SseError>>, StreamableHttpError<Self::Error>> {
        self.inner
            .get_stream(uri, session_id, last_event_id, auth_header, headers)
            .await
    }

    async fn get_stream_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<BoxStream<'static, Result<Sse, SseError>>, StreamableHttpError<Self::Error>> {
        self.inner
            .get_stream_with_max_sse_event_size(
                uri,
                session_id,
                last_event_id,
                auth_header,
                headers,
                max_sse_event_size,
            )
            .await
    }
}

/// Match rmcp's default HTTP settings, including its credential-safe redirects.
fn tool_http_client() -> Result<rmcp_http::Client, rmcp_http::Error> {
    rmcp_http::Client::builder()
        .pool_max_idle_per_host(0)
        .redirect(rmcp_http::redirect::Policy::custom(|attempt| {
            let preserves_body = matches!(
                attempt.status(),
                StatusCode::TEMPORARY_REDIRECT | StatusCode::PERMANENT_REDIRECT
            );
            let same_origin = attempt
                .previous()
                .first()
                .is_some_and(|original| original.origin() == attempt.url().origin());
            if !preserves_body || !same_origin {
                attempt.stop()
            } else if attempt.previous().len() > 10 {
                attempt.error("exceeded 10 redirects")
            } else {
                attempt.follow()
            }
        }))
        .build()
}

/// The transport of a forwarded tool call. Its HTTP client checks admission
/// before each request.
fn tool_transport(
    url: &str,
    headers: HashMap<HeaderName, HeaderValue>,
    admission: &ForwardAdmission,
) -> Result<StreamableHttpClientTransport<ToolHttpClient>, McpClientError> {
    let inner = tool_http_client().map_err(|error| McpClientError::Connection {
        url: url.to_owned(),
        message: error.to_string(),
    })?;
    Ok(StreamableHttpClientTransport::with_client(
        ToolHttpClient {
            inner,
            admission: admission.clone(),
        },
        transport_config(url, headers).reinit_on_expired_session(false),
    ))
}

#[expect(
    clippy::large_stack_frames,
    reason = "MCP client call with argument mapping"
)]
pub async fn call_tool(request: ToolInvocation<'_>) -> Result<CallToolResponse, McpClientError> {
    let ToolInvocation {
        address,
        tool_name,
        arguments,
        headers,
        admission,
        trace_meta: values,
    } = request;
    let meta = trace_meta(values);
    admission.admit()?;
    let url = address.to_owned();
    let transport = tool_transport(&url, headers, admission)?;

    let client = tokio::time::timeout(TIMEOUT, Box::pin(client_config().serve(transport)))
        .await
        .map_err(|_| McpClientError::Timeout { url: url.clone() })?
        .map_err(|e| connect_error(&url, &e))?;

    let mut params = tool_params(tool_name, &arguments);
    params.meta = meta;
    let result = tokio::time::timeout(TIMEOUT, Box::pin(client.peer().call_tool(params)))
        .await
        .map_err(|_| McpClientError::Timeout { url: url.clone() })?
        .map_err(|error| tool_dispatch_error(&url, tool_name, &error))?;

    let is_error = result.is_error.unwrap_or(false);
    let result = serde_json::to_value(result).map_err(|e| McpClientError::CallTool {
        url,
        tool_name: tool_name.to_owned(),
        message: format!("unsupported MCP tool result: {e}"),
    })?;
    Ok(CallToolResponse { result, is_error })
}

fn tool_params(tool_name: &str, arguments: &Value) -> CallToolRequestParams {
    let params = CallToolRequestParams::new(tool_name.to_owned());
    match arguments {
        Value::Object(args) => params.with_arguments(args.clone()),
        _ => params,
    }
}

fn tool_dispatch_error(url: &str, tool_name: &str, error: &ServiceError) -> McpClientError {
    if let ServiceError::TransportSend(error) = error
        && let Some(StreamableHttpError::Io(error)) = error
            .error
            .downcast_ref::<StreamableHttpError<rmcp_http::Error>>()
        && matches!(
            error
                .get_ref()
                .and_then(|source| source.downcast_ref::<McpClientError>()),
            Some(McpClientError::ForwardDeleted)
        )
    {
        return McpClientError::ForwardDeleted;
    }
    McpClientError::CallTool {
        url: url.to_owned(),
        tool_name: tool_name.to_owned(),
        message: call_tool_error_message(error),
    }
}

/// rmcp reports a result it cannot parse, such as a content block of an
/// unknown type, as an unexpected response. Name the likely cause.
fn call_tool_error_message(error: &rmcp::ServiceError) -> String {
    match error {
        rmcp::ServiceError::UnexpectedResponse => {
            "unsupported MCP tool result: the result is malformed or contains an unsupported content type".to_owned()
        }
        other => other.to_string(),
    }
}

pub async fn list_resources(url: &str) -> Result<Vec<Value>, McpClientError> {
    let client = connect(url).await?;
    tracing::debug!("connected to MCP server for resources/list");

    let client = &*client;
    let error = |url, message| McpClientError::ListResources { url, message };
    let resources = collect_pages(url, MAX_RESOURCES, error, |params| async move {
        let page = Box::pin(client.list_resources(Some(params))).await?;
        Ok((page.resources, page.next_cursor))
    })
    .await?;

    tracing::debug!(
        resource_count = resources.len(),
        "discovered resources from MCP server"
    );
    Ok(resources)
}

#[expect(clippy::large_stack_frames, reason = "MCP client call")]
pub async fn read_resource(
    url: &str,
    resource_uri: &str,
    request: ForwardRequest,
) -> Result<Value, McpClientError> {
    let url = url.to_owned();
    let meta = trace_meta(request.trace_meta);
    let transport = build_transport_with_headers(&url, request.headers);

    let client = tokio::time::timeout(TIMEOUT, Box::pin(client_config().serve(transport)))
        .await
        .map_err(|_| McpClientError::Timeout { url: url.clone() })?
        .map_err(|e| connect_error(&url, &e))?;

    let mut params = ReadResourceRequestParams::new(resource_uri.to_owned());
    params.meta = meta;

    let result = tokio::time::timeout(TIMEOUT, Box::pin(client.read_resource(params)))
        .await
        .map_err(|_| McpClientError::Timeout { url: url.clone() })?
        .map_err(|e| McpClientError::ReadResource {
            url: url.clone(),
            resource_uri: resource_uri.to_owned(),
            message: e.to_string(),
        })?;

    serde_json::to_value(result).map_err(|e| McpClientError::ReadResource {
        url,
        resource_uri: resource_uri.to_owned(),
        message: e.to_string(),
    })
}

pub async fn list_resource_templates(url: &str) -> Result<Vec<Value>, McpClientError> {
    let client = connect(url).await?;
    tracing::debug!("connected to MCP server for resources/templates/list");

    let client = &*client;
    let error = |url, message| McpClientError::ListResourceTemplates { url, message };
    let templates = collect_pages(url, MAX_RESOURCE_TEMPLATES, error, |params| async move {
        let page = Box::pin(client.list_resource_templates(Some(params))).await?;
        Ok((page.resource_templates, page.next_cursor))
    })
    .await?;

    tracing::debug!(
        template_count = templates.len(),
        "discovered resource templates from MCP server"
    );
    Ok(templates)
}

pub async fn list_prompts(url: &str) -> Result<Vec<Value>, McpClientError> {
    let client = connect(url).await?;
    tracing::debug!("connected to MCP server for prompts/list");

    let client = &*client;
    let error = |url, message| McpClientError::ListPrompts { url, message };
    let prompts = collect_pages(url, MAX_PROMPTS, error, |params| async move {
        let page = Box::pin(client.list_prompts(Some(params))).await?;
        Ok((page.prompts, page.next_cursor))
    })
    .await?;

    tracing::debug!(
        prompt_count = prompts.len(),
        "discovered prompts from MCP server"
    );
    Ok(prompts)
}

#[expect(clippy::large_stack_frames, reason = "MCP client call")]
pub async fn get_prompt(
    url: &str,
    prompt_name: &str,
    arguments: Option<serde_json::Map<String, Value>>,
    request: ForwardRequest,
) -> Result<Value, McpClientError> {
    let url = url.to_owned();
    let meta = trace_meta(request.trace_meta);
    let transport = build_transport_with_headers(&url, request.headers);

    let client = tokio::time::timeout(TIMEOUT, Box::pin(client_config().serve(transport)))
        .await
        .map_err(|_| McpClientError::Timeout { url: url.clone() })?
        .map_err(|e| connect_error(&url, &e))?;

    let mut params = GetPromptRequestParams::new(prompt_name.to_owned());
    params.meta = meta;
    if let Some(args) = arguments {
        params.arguments = Some(args);
    }

    let result = tokio::time::timeout(TIMEOUT, Box::pin(client.get_prompt(params)))
        .await
        .map_err(|_| McpClientError::Timeout { url: url.clone() })?
        .map_err(|e| McpClientError::GetPrompt {
            url: url.clone(),
            prompt_name: prompt_name.to_owned(),
            message: e.to_string(),
        })?;

    serde_json::to_value(result).map_err(|e| McpClientError::GetPrompt {
        url: url.clone(),
        prompt_name: prompt_name.to_owned(),
        message: e.to_string(),
    })
}

/// The result of one capability listing during forward discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Listing {
    /// The server returned the last page. The list is capped at the maximum
    /// item count for its type.
    Complete(Vec<Value>),
    /// The server does not implement the listing method (JSON-RPC
    /// method not found on the first page).
    Unsupported,
    /// The listing failed, timed out, or stopped before the last page.
    Incomplete(String),
}

#[derive(Debug)]
pub struct ForwardDiscovery {
    pub server_info: Option<McpServerInfo>,
    pub tools: Listing,
    pub resources: Listing,
    pub resource_templates: Listing,
    pub prompts: Listing,
}

/// Connect to a forward for discovery. Errors name no URL, because the
/// forward address can carry credentials.
async fn connect_for_discovery(
    url: &str,
    forward_headers: HashMap<HeaderName, HeaderValue>,
) -> Result<rmcp::service::RunningService<rmcp::RoleClient, ClientConfig>, McpClientError> {
    let transport = build_transport_with_headers(url, forward_headers);
    tokio::time::timeout(TIMEOUT, Box::pin(client_config().serve(transport)))
        .await
        .map_err(|_| McpClientError::Timeout {
            url: "[redacted]".to_owned(),
        })?
        .map_err(|e| {
            let mut error = connect_error("[redacted]", &e);
            if let McpClientError::Connection { message, .. } = &mut error {
                *message = "MCP handshake failed".to_owned();
            }
            error
        })
}

/// The identity and the capabilities that the server reported at initialization.
fn server_identity(info: &rmcp::model::ServerPeerInfo) -> Option<McpServerInfo> {
    let impl_info = info.server_info.as_ref()?;

    let offered = &info.capabilities;
    let capabilities = [
        ("tools", offered.tools.is_some()),
        ("resources", offered.resources.is_some()),
        ("prompts", offered.prompts.is_some()),
        ("logging", offered.logging.is_some()),
        ("completions", offered.completions.is_some()),
    ]
    .into_iter()
    .filter(|(_, present)| *present)
    .map(|(name, _)| name.to_owned())
    .collect();

    let extensions = info
        .capabilities
        .extensions
        .as_ref()
        .map(|ext| ext.keys().cloned().collect())
        .unwrap_or_default();

    Some(McpServerInfo {
        server_name: impl_info.name.clone(),
        version: impl_info.version.clone(),
        description: impl_info.description.clone(),
        website_url: impl_info.website_url.clone(),
        capabilities,
        extensions,
        instructions: info.instructions.clone(),
    })
}

pub async fn discover_forward(
    url: &str,
    forward_headers: HashMap<HeaderName, HeaderValue>,
) -> Result<ForwardDiscovery, McpClientError> {
    let client = connect_for_discovery(url, forward_headers).await?;

    tracing::debug!("connected to MCP server for forward discovery");

    let server_info = client.peer_info().and_then(|info| server_identity(&info));

    if let Some(si) = &server_info {
        log_server_identity(si);
    }

    let client = &*client;
    let tools = list_all_pages("tools/list", MAX_TOOLS, |params| async move {
        let page = Box::pin(client.list_tools(Some(params))).await?;
        Ok((page.tools, page.next_cursor))
    })
    .await;
    let (resources, resource_templates) = list_resource_capabilities(client).await;
    let prompts = list_all_pages("prompts/list", MAX_PROMPTS, |params| async move {
        let page = Box::pin(client.list_prompts(Some(params))).await?;
        Ok((page.prompts, page.next_cursor))
    })
    .await;

    Ok(ForwardDiscovery {
        server_info,
        tools,
        resources,
        resource_templates,
        prompts,
    })
}

fn log_server_identity(server_info: &McpServerInfo) {
    tracing::info!(
        server_name = %server_info.server_name,
        version = %server_info.version,
        "captured MCP server identity"
    );
}

/// List the resources and the resource templates of a forward.
async fn list_resource_capabilities(client: &rmcp::Peer<rmcp::RoleClient>) -> (Listing, Listing) {
    let resources = list_all_pages("resources/list", MAX_RESOURCES, |params| async move {
        let page = Box::pin(client.list_resources(Some(params))).await?;
        Ok((page.resources, page.next_cursor))
    })
    .await;
    let resource_templates = list_all_pages(
        "resources/templates/list",
        MAX_RESOURCE_TEMPLATES,
        |params| async move {
            let page = Box::pin(client.list_resource_templates(Some(params))).await?;
            Ok((page.resource_templates, page.next_cursor))
        },
    )
    .await;
    (resources, resource_templates)
}

/// Maximum number of pages read for one listing. A listing that still has a
/// next cursor after this many pages is incomplete.
const MAX_PAGES: usize = 100;

/// Read every page of one listing.
///
/// A JSON-RPC method-not-found error on the first page means the server does
/// not offer the capability. Any other error, a timeout, or exceeding the page
/// or item limit makes the listing incomplete.
async fn list_all_pages<T, F, Fut>(method: &str, max_items: usize, fetch: F) -> Listing
where
    T: serde::Serialize,
    F: Fn(PaginatedRequestParams) -> Fut,
    Fut: Future<Output = Result<(Vec<T>, Option<String>), ServiceError>>,
{
    let mut items = Vec::new();
    let mut cursor = None;

    for page_index in 0..MAX_PAGES {
        let params = PaginatedRequestParams::default().with_cursor(cursor);
        let (page, next_cursor) = match tokio::time::timeout(TIMEOUT, Box::pin(fetch(params))).await
        {
            Ok(Ok(page)) => page,
            Ok(Err(error)) => return failed_listing(method, page_index, &error),
            Err(_) => {
                tracing::warn!(method, "listing timed out during discovery");
                return Listing::Incomplete(format!("{method} timed out"));
            }
        };

        cursor = next_cursor.filter(|next| !next.is_empty());
        let remaining = max_items - items.len();
        if page.len() > remaining || (page.len() == remaining && cursor.is_some()) {
            tracing::warn!(method, max_items, "listing exceeds the maximum item count");
            return Listing::Incomplete(format!("{method} exceeds the {max_items} item limit"));
        }

        items.extend(page);
        if cursor.is_none() {
            tracing::debug!(method, count = items.len(), "listing complete");
            return Listing::Complete(to_values(items));
        }
    }

    tracing::warn!(method, "listing did not end within the page limit");
    Listing::Incomplete(format!("{method} did not end within {MAX_PAGES} pages"))
}

/// Classify a failed listing page. A JSON-RPC method-not-found error on the
/// first page means the server does not offer the capability.
fn failed_listing(method: &str, page_index: usize, error: &ServiceError) -> Listing {
    match error {
        ServiceError::McpError(e) if page_index == 0 && e.code == ErrorCode::METHOD_NOT_FOUND => {
            tracing::debug!(method, "listing not supported by the MCP server");
            Listing::Unsupported
        }
        _ => {
            tracing::warn!(method, "listing failed during discovery");
            Listing::Incomplete(format!("{method} failed"))
        }
    }
}

fn to_values<T: serde::Serialize>(items: Vec<T>) -> Vec<Value> {
    items
        .into_iter()
        .filter_map(|item| serde_json::to_value(item).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use wanaku_types::registry::{ForwardRegistry, ToolRegistry};
    use wiremock::matchers::{body_partial_json, header, method};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    use super::{McpClientError, McpInvoker as _, RmcpInvoker, list_tools};

    fn reply(result: Value) -> impl Fn(&Request) -> ResponseTemplate {
        move |request: &Request| {
            let id = serde_json::from_slice::<Value>(&request.body)
                .map(|body| body["id"].clone())
                .unwrap_or(Value::Null);
            ResponseTemplate::new(200)
                .set_body_json(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
        }
    }

    fn initialization_reply() -> impl Fn(&Request) -> ResponseTemplate {
        reply(json!({
            "protocolVersion": "2025-11-25",
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "upstream", "version": "1.0.0" }
        }))
    }

    async fn initialized_server() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_partial_json(json!({
                "method": "initialize",
                "params": { "protocolVersion": "2025-11-25" }
            })))
            .respond_with(initialization_reply())
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                json!({ "method": "notifications/initialized" }),
            ))
            .respond_with(ResponseTemplate::new(202))
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn initializes_with_a_handshake_protocol_version() {
        let server = initialized_server().await;
        Mock::given(method("POST"))
            .and(body_partial_json(json!({ "method": "tools/list" })))
            .respond_with(reply(json!({
                "tools": [{ "name": "echo", "inputSchema": { "type": "object" } }]
            })))
            .mount(&server)
            .await;

        let tools = list_tools(&server.uri()).await.expect("list tools");

        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "echo");
    }

    #[tokio::test]
    async fn tool_discovery_preserves_complete_definitions() -> Result<(), McpClientError> {
        let server = initialized_server().await;
        let definition = json!({
            "name": "echo", "description": "Echo", "title": "Echo input",
            "inputSchema": {"type": "object"},
            "outputSchema": {"type": "object", "properties": {"answer": {"type": "string"}}},
            "annotations": {"readOnlyHint": true, "idempotentHint": true},
            "_meta": {"example/version": 1},
            "icons": [{"src": "https://example.test/icon.png", "mimeType": "image/png"}]
        });
        mount(
            &server,
            json!({"method": "tools/list"}),
            reply(json!({"tools": [definition]})),
        )
        .await;
        let tools = list_tools(&server.uri()).await?;
        assert_eq!(tools, vec![definition]);
        Ok(())
    }

    #[tokio::test]
    async fn resource_reads_preserve_result_metadata_and_binary_content()
    -> Result<(), McpClientError> {
        let server = initialized_server().await;
        let expected = json!({
            "contents": [{"uri": "file:///image", "mimeType": "image/png", "blob": "aW1hZ2U="}],
            "_meta": {"example/revision": 3}
        });
        mount(
            &server,
            json!({"method": "resources/read"}),
            reply(expected.clone()),
        )
        .await;
        let result = RmcpInvoker
            .read_resource(&server.uri(), "file:///image", Default::default())
            .await?;
        assert_eq!(result, expected);
        Ok(())
    }

    fn error_reply(code: i64) -> impl Fn(&Request) -> ResponseTemplate {
        move |request: &Request| {
            let id = serde_json::from_slice::<Value>(&request.body)
                .map_or(Value::Null, |body| body["id"].clone());
            ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": "nope" }
            }))
        }
    }

    async fn mount(server: &MockServer, body: Value, response: impl wiremock::Respond + 'static) {
        Mock::given(method("POST"))
            .and(body_partial_json(body))
            .respond_with(response)
            .mount(server)
            .await;
    }

    /// Mount a tools listing whose second page fails after the first page
    /// succeeded.
    async fn mount_failing_tools_pages(server: &MockServer) {
        mount(
            server,
            json!({ "method": "tools/list", "params": { "cursor": "page-2" } }),
            error_reply(-32603),
        )
        .await;
        mount(
            server,
            json!({ "method": "tools/list" }),
            reply(json!({ "tools": [{ "name": "echo", "inputSchema": { "type": "object" } }], "nextCursor": "page-2" })),
        )
        .await;
    }

    /// Mount the optional listings as not implemented.
    async fn mount_unsupported_listings(server: &MockServer) {
        mount(
            server,
            json!({ "method": "resources/templates/list" }),
            error_reply(-32601),
        )
        .await;
        mount(
            server,
            json!({ "method": "prompts/list" }),
            error_reply(-32601),
        )
        .await;
    }

    #[tokio::test]
    async fn discovery_separates_unsupported_and_incomplete_listings() {
        let server = initialized_server().await;
        mount_failing_tools_pages(&server).await;
        mount(
            &server,
            json!({ "method": "resources/list" }),
            reply(json!({ "resources": [{ "name": "doc", "uri": "file:///doc" }] })),
        )
        .await;
        mount_unsupported_listings(&server).await;

        let discovery = super::discover_forward(&server.uri(), Default::default())
            .await
            .expect("discovery");

        assert!(
            matches!(&discovery.tools, super::Listing::Incomplete(reason) if reason.contains("tools/list")),
            "{:?}",
            discovery.tools
        );
        assert!(
            matches!(&discovery.resources, super::Listing::Complete(items) if items.len() == 1)
        );
        assert_eq!(discovery.resource_templates, super::Listing::Unsupported);
        assert_eq!(discovery.prompts, super::Listing::Unsupported);
    }

    #[tokio::test]
    async fn discovery_accepts_terminal_page_at_item_limit() {
        let listing = super::list_all_pages("tools/list", 2, |params| async move {
            Ok(if params.cursor.is_some() {
                (vec![2], Some(String::new()))
            } else {
                (vec![1], Some("page-2".to_owned()))
            })
        })
        .await;

        assert_eq!(listing, super::Listing::Complete(vec![json!(1), json!(2)]));
    }

    #[tokio::test]
    async fn discovery_rejects_listings_that_exceed_item_limit() {
        for (page, cursor) in [(vec![1, 2, 3], None), (vec![1, 2], Some("page-2"))] {
            let listing = super::list_all_pages("tools/list", 2, |params| {
                assert!(params.cursor.is_none());
                std::future::ready(Ok((page.clone(), cursor.map(str::to_owned))))
            })
            .await;

            assert_eq!(
                listing,
                super::Listing::Incomplete("tools/list exceeds the 2 item limit".to_owned())
            );
        }
    }

    async fn tool_server(result: Value) -> MockServer {
        let server = initialized_server().await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                json!({"method": "tools/call", "params": {
                    "name": "route_support", "arguments": {"message": "billing"}
                }}),
            ))
            .respond_with(reply(result))
            .expect(1)
            .mount(&server)
            .await;
        server
    }

    fn registered_tool(
        address: &str,
    ) -> (crate::registry::RuntimeRegistry, super::ForwardAdmission) {
        let registry = crate::registry::RuntimeRegistry::new();
        registry.register_forward(
            serde_json::from_value(json!({"name": "upstream", "address": address}))
                .expect("forward"),
        );
        registry.register_tool(
            serde_json::from_value(json!({
                "name": "echo",
                "uri": "echo",
                "description": "echo",
                "type": "mcp-forward",
                "forwardId": "upstream",
                "inputSchema": {"type": "object"}
            }))
            .expect("tool"),
        );
        let (_, admission) = registry
            .select_tool_for_invocation("default", "echo")
            .expect("tool selection");
        (registry, admission.expect("forward admission"))
    }

    /// Mount a `tools/call` handler that replies `expected` times.
    async fn mount_tool_call(server: &MockServer, expected: u64) {
        Mock::given(method("POST"))
            .and(body_partial_json(json!({"method": "tools/call"})))
            .respond_with(reply(json!({"content": []})))
            .expect(expected)
            .mount(server)
            .await;
    }

    /// Call the `echo` tool through the production adapter.
    async fn call_echo(
        address: &str,
        admission: &super::ForwardAdmission,
    ) -> Result<super::CallToolResponse, McpClientError> {
        RmcpInvoker
            .call_tool(super::ToolInvocation {
                address,
                tool_name: "echo",
                arguments: json!({}),
                headers: Default::default(),
                trace_meta: Default::default(),
                admission,
            })
            .await
    }

    fn is_forward_deleted<T>(
        result: &Result<T, super::StreamableHttpError<rmcp_http::Error>>,
    ) -> bool {
        matches!(
            result,
            Err(super::StreamableHttpError::Io(error)) if error
                .get_ref()
                .and_then(|source| source.downcast_ref::<McpClientError>())
                .is_some_and(|source| matches!(source, McpClientError::ForwardDeleted))
        )
    }

    #[tokio::test]
    async fn deletion_before_http_handoff_prevents_pending_post() {
        use super::{StreamableHttpClient as _, StreamableHttpResponseLimits};

        let server = MockServer::start().await;
        mount_tool_call(&server, 0).await;
        let address = server.uri();
        let (registry, admission) = registered_tool(&address);
        let client = super::ToolHttpClient {
            inner: super::tool_http_client().expect("HTTP client"),
            admission,
        };
        let request = serde_json::from_value(json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "echo"}
        }))
        .expect("tool request");
        // rmcp has offered the POST to the HTTP client, but the dispatch
        // future has not been polled yet.
        let pending = client.post_message_with_response_limits(
            address.into(),
            request,
            None,
            None,
            Default::default(),
            StreamableHttpResponseLimits::default(),
        );
        assert!(registry.remove_forward("upstream"));
        assert!(is_forward_deleted(&pending.await));
        server.verify().await;
    }

    #[tokio::test]
    async fn deletion_during_mcp_handshake_prevents_tool_dispatch() {
        let server = MockServer::start().await;
        let address = server.uri();
        let (registry, admission) = registered_tool(&address);

        let initialize = initialization_reply();
        Mock::given(method("POST"))
            .and(body_partial_json(json!({"method": "initialize"})))
            .respond_with(move |request: &Request| {
                assert!(registry.remove_forward("upstream"));
                initialize(request)
            })
            .expect(1)
            .mount(&server)
            .await;
        mount(
            &server,
            json!({"method": "notifications/initialized"}),
            ResponseTemplate::new(202),
        )
        .await;
        mount_tool_call(&server, 0).await;

        let result = call_echo(&address, &admission).await;
        assert!(matches!(result, Err(McpClientError::ForwardDeleted)));
        server.verify().await;
    }

    #[tokio::test]
    async fn expired_session_does_not_replay_a_tool_call() {
        let server = MockServer::start().await;
        let initialize = initialization_reply();
        Mock::given(method("POST"))
            .and(body_partial_json(json!({"method": "initialize"})))
            .respond_with(move |request: &Request| {
                initialize(request).insert_header("mcp-session-id", "upstream-session")
            })
            .expect(1)
            .mount(&server)
            .await;
        mount(
            &server,
            json!({"method": "notifications/initialized"}),
            ResponseTemplate::new(202),
        )
        .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(405))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_partial_json(json!({"method": "tools/call"})))
            .and(header("mcp-session-id", "upstream-session"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;

        let result = call_echo(&server.uri(), &Default::default()).await;
        assert!(matches!(result, Err(McpClientError::CallTool { .. })));
        server.verify().await;
    }

    #[tokio::test]
    async fn forwards_complete_mixed_content_and_tool_errors() {
        for is_error in [false, true] {
            let result = json!({
                "content": [
                    {"type": "text", "text": "billing", "annotations": {"priority": 0.5}},
                    {"type": "image", "data": "aW1hZ2U=", "mimeType": "image/png"},
                    {"type": "audio", "data": "YXVkaW8=", "mimeType": "audio/wav"},
                    {"type": "resource", "resource": {"uri": "file:///result.txt", "text": "result"}},
                    {"type": "resource", "resource": {"uri": "file:///result.bin", "blob": "Ymlu"}},
                    {"type": "resource_link", "uri": "https://example.com/result", "name": "result"}
                ],
                "structuredContent": {"label": "billing", "count": 2},
                "isError": is_error,
                "_meta": {"revision": "1"}
            });
            let server = tool_server(result.clone()).await;
            // Call through the production adapter that the filters use.
            let response = RmcpInvoker
                .call_tool(super::ToolInvocation {
                    address: &server.uri(),
                    tool_name: "route_support",
                    arguments: json!({"message": "billing"}),
                    headers: Default::default(),
                    trace_meta: Default::default(),
                    admission: &Default::default(),
                })
                .await
                .expect("call tool");
            assert_eq!(response.result, result);
            assert_eq!(response.is_error, is_error);
        }
    }

    #[tokio::test]
    async fn serializes_sep_414_context_in_request_meta() {
        let server = tool_server(json!({"content": []})).await;
        let meta = json!({
            "traceparent": "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            "tracestate": "vendor=opaque",
            "baggage": "key=value",
        });
        let url = server.uri();
        RmcpInvoker
            .call_tool(super::ToolInvocation {
                address: &url,
                tool_name: "route_support",
                arguments: json!({"message": "billing"}),
                headers: Default::default(),
                trace_meta: meta.as_object().expect("meta map").clone(),
                admission: &Default::default(),
            })
            .await
            .expect("tool call");
        let requests = server.received_requests().await.expect("recorded requests");
        let tool_call = requests
            .iter()
            .filter_map(|request| request.body_json::<Value>().ok())
            .find(|body| body["method"] == "tools/call")
            .expect("tool call");
        for key in ["traceparent", "tracestate", "baggage"] {
            assert_eq!(tool_call["params"]["_meta"][key], meta[key]);
        }
    }

    #[tokio::test]
    async fn rejects_unsupported_content_without_silent_loss() {
        let server = tool_server(json!({"content": [{"type": "unknown_future_type"}]})).await;
        let response = super::call_tool(super::ToolInvocation {
            address: &server.uri(),
            tool_name: "route_support",
            arguments: json!({"message": "billing"}),
            headers: Default::default(),
            trace_meta: Default::default(),
            admission: &Default::default(),
        })
        .await
        .expect_err("unsupported content");
        assert!(matches!(
            &response,
            super::McpClientError::CallTool { message, .. } if message ==
                "unsupported MCP tool result: the result is malformed or contains an unsupported content type"
        ));
    }

    #[tokio::test]
    async fn preserves_explicit_null_structured_content() {
        let server = tool_server(json!({"content": [], "structuredContent": null})).await;
        let response = super::call_tool(super::ToolInvocation {
            address: &server.uri(),
            tool_name: "route_support",
            arguments: json!({"message": "billing"}),
            headers: Default::default(),
            trace_meta: Default::default(),
            admission: &Default::default(),
        })
        .await
        .expect("call tool");
        assert_eq!(
            response.result,
            json!({"content": [], "structuredContent": null})
        );
        assert!(!response.is_error);
    }

    async fn rejecting_server(status: u16, challenge: Option<&str>) -> MockServer {
        let server = MockServer::start().await;
        let mut response = ResponseTemplate::new(status);
        if let Some(challenge) = challenge {
            response = response.insert_header("www-authenticate", challenge);
        }
        Mock::given(method("POST"))
            .respond_with(response)
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn reports_auth_required_on_401_challenge() {
        let server = rejecting_server(401, Some("Bearer resource_metadata=\"x\"")).await;
        let error = list_tools(&server.uri()).await.expect_err("401");
        assert!(matches!(error, super::McpClientError::AuthRequired { .. }));
        assert_eq!(
            error.to_string(),
            format!(
                "MCP server at {} requires authentication (HTTP 401)",
                server.uri()
            )
        );
    }

    #[tokio::test]
    async fn reports_insufficient_scope_on_403_challenge() {
        let server = rejecting_server(403, Some("Bearer error=\"insufficient_scope\"")).await;
        let url = format!("{}/mcp?token=fixture-secret", server.uri());
        let error = super::discover_forward(&url, Default::default())
            .await
            .expect_err("403");
        let requests = server.received_requests().await.expect("recorded requests");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].url.path(), "/mcp");
        assert_eq!(requests[0].url.query(), Some("token=fixture-secret"));
        assert_eq!(
            error.to_string(),
            "MCP server at [redacted] rejected the credential: insufficient scope (HTTP 403)"
        );
        assert!(matches!(
            error,
            super::McpClientError::InsufficientScope { .. }
        ));
    }

    #[tokio::test]
    async fn reports_other_handshake_failures_as_connection_errors() {
        let server = rejecting_server(500, None).await;
        let error = list_tools(&server.uri()).await.expect_err("500");
        assert!(matches!(error, super::McpClientError::Connection { .. }));
    }
}
