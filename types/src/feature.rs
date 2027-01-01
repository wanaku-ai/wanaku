use http::Response;
use praxis_filter::{FilterRegistry, PipelineExtension};

use crate::identity::RequestIdentity;

/// Bundles the HTTP request components dispatched to [`Feature::handle_route`].
///
/// Built once per management API request and shared across all features
/// during route dispatch. Fields map directly to the incoming Pingora
/// `ServerSession` request.
#[derive(Debug)]
pub struct HttpContext<'a> {
    /// HTTP method (`"GET"`, `"POST"`, …).
    pub method: &'a str,
    /// Request path, e.g. `"/api/v1/evaluators"`.
    pub path: &'a str,
    /// Raw query string, if present.
    pub query: Option<&'a str>,
    /// Request body (read once for POST/PUT/PATCH, `None` otherwise).
    pub body: Option<&'a str>,
    /// HTTP headers forwarded from the client.
    pub headers: &'a http::HeaderMap,
    /// Verified identity of the requester. Never read it from `headers`.
    pub identity: Option<&'a RequestIdentity>,
}

impl<'a> HttpContext<'a> {
    /// Creates a new HTTP context from the request components.
    #[must_use]
    pub const fn new(
        method: &'a str,
        path: &'a str,
        query: Option<&'a str>,
        body: Option<&'a str>,
        headers: &'a http::HeaderMap,
    ) -> Self {
        Self {
            method,
            path,
            query,
            body,
            headers,
            identity: None,
        }
    }

    /// Attach the identity that a trusted adapter established.
    #[must_use]
    pub const fn with_identity(mut self, identity: Option<&'a RequestIdentity>) -> Self {
        self.identity = identity;
        self
    }

    /// The redacted requester label for revision records.
    #[must_use]
    pub fn actor(&self) -> Option<String> {
        self.identity.map(|identity| identity.actor().to_owned())
    }
}

#[async_trait::async_trait]
pub trait Feature: Send + Sync {
    fn name(&self) -> &'static str;

    fn register_filters(&self, registry: &mut FilterRegistry);

    fn pipeline_extensions(&self) -> Vec<Box<dyn PipelineExtension>>;

    async fn handle_route(&self, ctx: &HttpContext<'_>) -> Option<Response<Vec<u8>>>;

    /// Whether [`Self::handle_route`] handles this non-GET request without a
    /// management write.
    ///
    /// The server runs management writes on blocking tasks and limits how many
    /// run at once. Return `true` for a route that does not block the thread
    /// and does not change management state, so that it cannot use up the
    /// write limit or fail because of it.
    fn bypasses_write_limit(&self, _method: &str, _path: &str) -> bool {
        false
    }

    fn load_yaml_config(&self, root: &serde_yaml::Value);

    fn load_env_config(&self);

    /// Reject invalid required configuration before listeners start.
    fn validate_startup(&self) -> Result<(), String> {
        Ok(())
    }
}
