use bytes::Bytes;
use praxis_filter::{
    BodyAccess, BodyMode, FilterAction, FilterError, HttpFilter, HttpFilterContext,
};
use serde_json::Value;
use wanaku_infra::trace::RequestTrace;
use wanaku_types::trace::SpanCategory;

pub struct ConversationTraceFilter {
    category: SpanCategory,
}

impl ConversationTraceFilter {
    pub fn from_config(config: &serde_yaml::Value) -> Result<Box<dyn HttpFilter>, FilterError> {
        let category = if config.get("inference").and_then(serde_yaml::Value::as_bool) == Some(true)
        {
            SpanCategory::InferenceRequest
        } else {
            SpanCategory::McpRequest
        };
        Ok(Box::new(Self { category }))
    }
}

#[async_trait::async_trait]
impl HttpFilter for ConversationTraceFilter {
    fn name(&self) -> &'static str {
        "wanaku_conversation_trace"
    }

    fn runs_request_head(&self) -> bool {
        true
    }

    async fn on_request_head(
        &self,
        ctx: &mut HttpFilterContext<'_>,
    ) -> Result<FilterAction, FilterError> {
        if ctx.request.method != http::Method::OPTIONS {
            RequestTrace::start(ctx, self.category, None, None);
        }
        Ok(FilterAction::Continue)
    }

    fn emit_deferred_record(&self, ctx: &HttpFilterContext<'_>, status: u16) -> bool {
        if let Some(trace) = ctx.extensions.get::<RequestTrace>() {
            trace.deferred_status(status);
        }
        // Allow the configured access logger to emit its own record.
        false
    }

    fn request_body_access(&self) -> BodyAccess {
        BodyAccess::ReadOnly
    }

    fn request_body_mode(&self) -> BodyMode {
        BodyMode::Stream
    }

    async fn on_request_body(
        &self,
        ctx: &mut HttpFilterContext<'_>,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
    ) -> Result<FilterAction, FilterError> {
        if end_of_stream && ctx.request.method != http::Method::OPTIONS {
            if self.category == SpanCategory::InferenceRequest {
                let conversation = ctx
                    .get_metadata(wanaku_types::metadata::TRACE_CONVERSATION_KEY)
                    .map(str::to_owned);
                RequestTrace::start(ctx, self.category, None, conversation.as_deref());
            } else {
                let parsed = body
                    .as_ref()
                    .and_then(|body| serde_json::from_slice::<Value>(body).ok());
                let fallback = parsed
                    .as_ref()
                    .and_then(|request| request.pointer("/params/arguments/x-request-id"))
                    .and_then(Value::as_str);
                RequestTrace::start(ctx, self.category, parsed.as_ref(), fallback);
            }
        }
        Ok(FilterAction::Continue)
    }

    async fn on_request(
        &self,
        ctx: &mut HttpFilterContext<'_>,
    ) -> Result<FilterAction, FilterError> {
        if ctx.request.method == http::Method::OPTIONS {
            return Ok(FilterAction::Continue);
        }
        RequestTrace::start(ctx, self.category, None, None);
        if self.category == SpanCategory::InferenceRequest {
            let propagation = RequestTrace::forward_meta(ctx);
            for key in ["traceparent", "tracestate", "baggage"] {
                if let Some(value) = propagation.get(key).and_then(Value::as_str)
                    && let Ok(value) = http::HeaderValue::from_str(value)
                {
                    ctx.request_headers_to_set
                        .push((http::HeaderName::from_static(key), value));
                } else if !propagation.is_empty() {
                    ctx.request_headers_to_remove
                        .push(http::HeaderName::from_static(key));
                }
            }
        }
        Ok(FilterAction::Continue)
    }

    async fn on_response(
        &self,
        ctx: &mut HttpFilterContext<'_>,
    ) -> Result<FilterAction, FilterError> {
        if let Some(trace) = ctx.extensions.get::<RequestTrace>()
            && let Some(response) = &ctx.response_header
        {
            trace.response_status(response.status.as_u16());
            if ctx.request.method == http::Method::HEAD
                || matches!(
                    response.status,
                    http::StatusCode::NO_CONTENT | http::StatusCode::NOT_MODIFIED
                )
                || response
                    .headers
                    .get(http::header::CONTENT_LENGTH)
                    .is_some_and(|value| value == "0")
            {
                trace.complete_response();
            }
        }
        Ok(FilterAction::Continue)
    }

    fn response_body_access(&self) -> BodyAccess {
        BodyAccess::ReadOnly
    }

    fn on_response_body(
        &self,
        ctx: &mut HttpFilterContext<'_>,
        _body: &mut Option<Bytes>,
        end_of_stream: bool,
    ) -> Result<FilterAction, FilterError> {
        if end_of_stream && let Some(trace) = ctx.extensions.get::<RequestTrace>() {
            trace.complete_response();
        }
        Ok(FilterAction::Continue)
    }
}

pub struct UnsupportedMcpFilter;

impl UnsupportedMcpFilter {
    pub fn from_config(_config: &serde_yaml::Value) -> Result<Box<dyn HttpFilter>, FilterError> {
        Ok(Box::new(Self))
    }
}

#[async_trait::async_trait]
impl HttpFilter for UnsupportedMcpFilter {
    fn name(&self) -> &'static str {
        "wanaku_mcp_unsupported"
    }

    async fn on_request(
        &self,
        ctx: &mut HttpFilterContext<'_>,
    ) -> Result<FilterAction, FilterError> {
        let response = praxis_filter::Rejection::status(200)
            .with_header("content-type", "application/json")
            .with_body(Bytes::from_static(
                br#"{"jsonrpc":"2.0","error":{"code":-32601,"message":"method not supported"},"id":null}"#,
            ));
        let result = Ok(FilterAction::Reject(response));
        RequestTrace::terminal(ctx, &result);
        result
    }
}
