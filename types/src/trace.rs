//! Payload-free records for conversation timelines.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum SpanCategory {
    InferenceRequest,
    McpRequest,
    ActionPolicy,
    Evaluator,
    EvaluatorLlm,
    SchemaValidation,
    SchemaRetry,
    WasmAction,
    ToolResolution,
    ForwardedTool,
}

impl SpanCategory {
    pub const fn is_request(self) -> bool {
        matches!(self, Self::InferenceRequest | Self::McpRequest)
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::InferenceRequest => "inference.request",
            Self::McpRequest => "mcp.request",
            Self::ActionPolicy => "action_policy.evaluate",
            Self::Evaluator => "evaluator.execute",
            Self::EvaluatorLlm => "evaluator.llm",
            Self::SchemaValidation => "schema.validate",
            Self::SchemaRetry => "schema.retry",
            Self::WasmAction => "wasm.execute",
            Self::ToolResolution => "tool.resolve",
            Self::ForwardedTool => "mcp.forward_tool",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum SpanStatus {
    Ok,
    Rejected,
    Error,
    Timeout,
    Incomplete,
}

/// Fixed allowlist of attributes. No arbitrary strings or payloads.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SpanAttributes {
    pub http_status: Option<u16>,
    pub component: Option<String>,
    pub remote_parent_supplied: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SpanLink {
    pub trace_id: String,
    pub span_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SpanRecord {
    pub conversation_id: String,
    pub trace_id: String,
    pub request_id: String,
    pub span_id: String,
    pub parent_span_id: Option<String>,
    pub links: Vec<SpanLink>,
    pub name: String,
    pub category: SpanCategory,
    pub start_unix_us: u64,
    pub inclusive_us: u64,
    pub exclusive_us: u64,
    pub status: SpanStatus,
    pub attributes: SpanAttributes,
}

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Retention {
    pub evicted_traces: u64,
    pub dropped_spans: u64,
    pub incomplete: bool,
}

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CategoryTime {
    pub inclusive_us: u64,
    pub exclusive_us: u64,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Timeline {
    pub spans: Vec<SpanRecord>,
    pub total: usize,
    pub observed_us: u64,
    pub unobserved_us: u64,
    pub requests: usize,
    pub incomplete_requests: usize,
    pub requests_with_remote_parent: usize,
    pub requests_with_retained_parent: usize,
    pub correlation_incomplete: bool,
    /// Trace IDs whose earlier spans may have been evicted, before pagination.
    pub possibly_partial_trace_ids: Vec<String>,
    pub category_totals: BTreeMap<SpanCategory, CategoryTime>,
    pub retention: Retention,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ConversationSummary {
    pub conversation_id: String,
    pub trace_count: usize,
    pub last_start_unix_us: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ConversationPage {
    pub conversations: Vec<ConversationSummary>,
    pub total: usize,
    pub retention: Retention,
}

#[derive(Debug, Clone, Copy)]
pub struct TracePage {
    pub offset: usize,
    pub limit: usize,
}

#[derive(Debug, Clone, Copy)]
pub enum TimelineQuery<'a> {
    Trace(&'a str),
    Conversation(&'a str),
}

#[derive(Debug, Default, Clone, Copy)]
pub struct ConversationFilter<'a> {
    pub prefix: Option<&'a str>,
    pub since_unix_us: Option<u64>,
}

/// Validate a session identifier before retaining it or using it in a path.
pub fn conversation_id(value: &str) -> Option<&str> {
    (!value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~')))
    .then_some(value)
}

/// Generate a nonzero, lowercase W3C identifier.
pub fn new_trace_id() -> String {
    format!("{:032x}", rand::random_range(1..=u128::MAX))
}

pub fn new_span_id() -> String {
    format!("{:016x}", rand::random_range(1..=u64::MAX))
}
