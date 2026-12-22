use http::{Response, StatusCode};
use praxis_filter::{FilterRegistry, PipelineExtension, RequestExtensions};
use wanaku_infra::trace::TraceStore;
use wanaku_types::feature::{Feature, HttpContext};
use wanaku_types::http_response::{json_err, json_ok};
use wanaku_types::trace::{ConversationFilter, TimelineQuery, TracePage, conversation_id};

const DEFAULT_SPANS: usize = 4096;
const MAX_SPANS: usize = 65_536;

pub(crate) struct ConversationTraceFeature(TraceStore);

impl ConversationTraceFeature {
    pub(crate) fn from_env() -> Self {
        let capacity = std::env::var("WANAKU_TRACE_MAX_SPANS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(DEFAULT_SPANS)
            .min(MAX_SPANS);
        Self(TraceStore::new(capacity))
    }

    fn list(&self, query: &Query) -> Response<Vec<u8>> {
        let filter = ConversationFilter {
            prefix: query.conversation_prefix.as_deref(),
            since_unix_us: query.since_unix_us,
        };
        json_ok(&serde_json::json!(self.0.conversations(query.page, filter)))
    }

    fn timeline(&self, timeline: TimelineQuery<'_>, query: &Query) -> Response<Vec<u8>> {
        if query.conversation_prefix.is_some() || query.since_unix_us.is_some() {
            return json_err(
                StatusCode::BAD_REQUEST,
                "Timeline queries support offset and limit",
            );
        }
        self.0.timeline(timeline, query.page).map_or_else(
            || json_err(StatusCode::NOT_FOUND, "No retained spans"),
            |data| json_ok(&serde_json::json!(data)),
        )
    }
}

struct StoreExtension(TraceStore);

impl PipelineExtension for StoreExtension {
    fn prepare(&self, extensions: &mut RequestExtensions) {
        extensions.insert(self.0.clone());
    }
}

enum Route<'a> {
    List,
    Clear,
    Conversation(&'a str),
    Trace(&'a str),
}

fn resolve<'a>(method: &str, path: &'a str) -> Option<Route<'a>> {
    let path = path.strip_prefix("/api/v1/")?;
    match (method, path.split_once('/')) {
        ("GET", None) if path == "conversations" => Some(Route::List),
        ("DELETE", None) if path == "traces" => Some(Route::Clear),
        ("GET", Some(("conversations", id))) if identifier(id) => Some(Route::Conversation(id)),
        ("GET", Some(("traces", id))) if identifier(id) => Some(Route::Trace(id)),
        _ => None,
    }
}

fn identifier(value: &str) -> bool {
    conversation_id(value).is_some()
}

struct Query {
    page: TracePage,
    conversation_prefix: Option<String>,
    since_unix_us: Option<u64>,
}

impl Query {
    fn parse(query: Option<&str>) -> Result<Self, &'static str> {
        let mut result = Self {
            page: TracePage {
                offset: 0,
                limit: 100,
            },
            conversation_prefix: None,
            since_unix_us: None,
        };
        for (key, value) in form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
            match key.as_ref() {
                "offset" => result.page.offset = value.parse().map_err(|_| "Invalid offset")?,
                "limit" => {
                    result.page.limit = value
                        .parse()
                        .ok()
                        .filter(|n| (1..=500).contains(n))
                        .ok_or("Limit must be between 1 and 500")?;
                }
                "conversation_prefix" => result.conversation_prefix = Some(value.into_owned()),
                "since_unix_us" => {
                    result.since_unix_us =
                        Some(value.parse().map_err(|_| "Invalid since_unix_us")?);
                }
                _ => return Err("Unknown trace query parameter"),
            }
        }
        Ok(result)
    }
}

#[async_trait::async_trait]
impl Feature for ConversationTraceFeature {
    fn name(&self) -> &'static str {
        "conversation_trace"
    }

    fn register_filters(&self, _registry: &mut FilterRegistry) {}

    fn pipeline_extensions(&self) -> Vec<Box<dyn PipelineExtension>> {
        vec![Box::new(StoreExtension(self.0.clone()))]
    }

    async fn handle_route(&self, ctx: &HttpContext<'_>) -> Option<Response<Vec<u8>>> {
        let route = resolve(ctx.method, ctx.path)?;
        if matches!(route, Route::Clear) {
            self.0.clear();
            return Some(json_ok(&serde_json::json!(true)));
        }
        let query = match Query::parse(ctx.query) {
            Ok(query) => query,
            Err(message) => return Some(json_err(StatusCode::BAD_REQUEST, message)),
        };
        let timeline = match route {
            Route::List => return Some(self.list(&query)),
            Route::Conversation(id) => TimelineQuery::Conversation(id),
            Route::Trace(id) => TimelineQuery::Trace(id),
            Route::Clear => return None,
        };
        Some(self.timeline(timeline, &query))
    }

    fn load_yaml_config(&self, _root: &serde_yaml::Value) {}

    fn load_env_config(&self) {}
}
