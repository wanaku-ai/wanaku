//! Bounded in-memory trace retention and request-scoped recording.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::hash::{BuildHasher, RandomState};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use opentelemetry::{
    Context,
    trace::{FutureExt as _, SpanContext, TraceContextExt as _, Tracer as _, TracerProvider as _},
};
use opentelemetry_sdk::trace::{Sampler, SdkTracer, SdkTracerProvider};
use praxis_filter::{
    ErrorResponseContext, ErrorResponseFormatter, ErrorResponseFormatterHandle, FilterAction,
    FilterError, FormattedErrorResponse, HttpFilterContext, RequestExtensions,
};
use serde_json::{Map, Value};
use tracing::Instrument as _;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;
use wanaku_types::trace::{
    ConversationFilter, ConversationPage, ConversationSummary, Retention, SpanAttributes,
    SpanCategory, SpanLink, SpanRecord, SpanStatus, Timeline, TimelineQuery, TracePage,
    conversation_id, new_request_id,
};

const REQUEST_SPAN_LIMIT: usize = 128;
const PRAXIS_REQUEST_SPAN: &str = "http_request";

#[derive(Clone)]
pub struct TraceStore {
    state: Arc<Mutex<StoreState>>,
    capacity: usize,
}

#[derive(Default)]
struct StoreState {
    traces: VecDeque<Vec<SpanRecord>>,
    retired: VecDeque<String>,
    retirement_history: RetirementHistory,
    span_count: usize,
    retention: Retention,
    generation: u64,
}

/// Preserve evidence of retired IDs after the exact queue rolls over.
#[derive(Default)]
struct RetirementHistory {
    hash: RandomState,
    words: Vec<u64>,
}

impl RetirementHistory {
    fn positions(&self, id: &str) -> [usize; 3] {
        let hash = self.hash.hash_one(id);
        let bits = self.words.len() * u64::BITS as usize;
        [0, 21, 42]
            .map(|shift| usize::try_from((hash >> shift) & 0x1f_ffff).unwrap_or_default() % bits)
    }

    fn remember(&mut self, id: &str) {
        if self.words.is_empty() {
            self.words.resize(32_768, 0);
        }
        for bit in self.positions(id) {
            self.words[bit / 64] |= 1 << (bit % 64);
        }
    }

    fn may_contain(&self, id: &str) -> bool {
        !self.words.is_empty()
            && self
                .positions(id)
                .into_iter()
                .all(|bit| self.words[bit / 64] & (1 << (bit % 64)) != 0)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl TraceStore {
    pub fn new(capacity: usize) -> Self {
        Self {
            state: Arc::default(),
            capacity,
        }
    }

    pub fn clear(&self) {
        let mut state = lock(&self.state);
        *state = StoreState {
            generation: state.generation.wrapping_add(1),
            ..StoreState::default()
        };
    }

    fn retain(&self, generation: u64, spans: Vec<SpanRecord>, overflow: u64) {
        let mut state = lock(&self.state);
        if generation != state.generation {
            return;
        }
        let Some(root) = spans.last() else { return };
        let trace_id = &root.trace_id;
        let previous = state
            .traces
            .iter()
            .position(|trace| trace[0].trace_id == *trace_id);
        let previous_len = previous.map_or(0, |index| state.traces[index].len());
        if overflow > 0
            || spans.len() + previous_len > self.capacity
            || state.retired.contains(trace_id)
        {
            let dropped = u64::try_from(spans.len()).unwrap_or(u64::MAX) + overflow;
            state.discard(previous, trace_id, dropped, self.capacity);
            return;
        }
        state.append(previous, spans, self.capacity);
    }

    pub fn conversations(
        &self,
        page: TracePage,
        filter: ConversationFilter<'_>,
    ) -> ConversationPage {
        let state = lock(&self.state);
        let mut conversations: Vec<_> = state
            .conversation_summaries(filter.prefix)
            .into_values()
            .filter(|entry| {
                filter
                    .since_unix_us
                    .is_none_or(|since| entry.last_start_unix_us >= since)
            })
            .collect();
        conversations.sort_by_key(|entry| std::cmp::Reverse(entry.last_start_unix_us));
        ConversationPage {
            total: conversations.len(),
            conversations: conversations
                .into_iter()
                .skip(page.offset)
                .take(page.limit)
                .collect(),
            retention: state.retention,
        }
    }

    pub fn timeline(&self, query: TimelineQuery<'_>, page: TracePage) -> Option<Timeline> {
        let (spans, retention, possibly_partial_trace_ids) = {
            let state = lock(&self.state);
            let spans = state.matching_spans(query);
            let possibly_partial_trace_ids = state.possibly_partial_trace_ids(&spans);
            (spans, state.retention, possibly_partial_trace_ids)
        };
        (!spans.is_empty()).then(|| {
            let mut timeline = summarize(spans, page, retention);
            timeline.possibly_partial_trace_ids = possibly_partial_trace_ids;
            timeline
        })
    }
}

impl StoreState {
    fn discard(&mut self, previous: Option<usize>, trace_id: &str, dropped: u64, capacity: usize) {
        if let Some(index) = previous {
            self.evict(index, capacity);
        } else {
            self.retire(trace_id.to_owned(), capacity);
        }
        self.retention.dropped_spans += dropped;
        self.retention.incomplete = true;
    }

    fn append(&mut self, previous: Option<usize>, spans: Vec<SpanRecord>, capacity: usize) {
        let mut trace = previous
            .and_then(|index| self.traces.remove(index))
            .unwrap_or_default();
        self.span_count -= trace.len();
        trace.extend(spans);
        while self.span_count + trace.len() > capacity {
            self.evict(0, capacity);
        }
        self.span_count += trace.len();
        self.traces.push_back(trace);
    }

    fn conversation_summaries(&self, prefix: Option<&str>) -> BTreeMap<&str, ConversationSummary> {
        let mut summaries = BTreeMap::<_, ConversationSummary>::new();
        for trace in &self.traces {
            for (id, latest) in conversations_in(trace) {
                if prefix.is_some_and(|prefix| !id.starts_with(prefix)) {
                    continue;
                }
                let entry = summaries.entry(id).or_insert_with(|| ConversationSummary {
                    conversation_id: id.to_owned(),
                    trace_count: 0,
                    last_start_unix_us: 0,
                });
                entry.trace_count += 1;
                entry.last_start_unix_us = entry.last_start_unix_us.max(latest);
            }
        }
        summaries
    }

    fn matching_spans(&self, query: TimelineQuery<'_>) -> Vec<SpanRecord> {
        self.traces
            .iter()
            .filter(|trace| match query {
                TimelineQuery::Trace(id) => trace[0].trace_id == id,
                TimelineQuery::Conversation(id) => {
                    trace.iter().any(|span| span.conversation_id == id)
                }
            })
            .flatten()
            .filter(|span| match query {
                TimelineQuery::Trace(_) => true,
                TimelineQuery::Conversation(id) => span.conversation_id == id,
            })
            .cloned()
            .collect()
    }

    fn possibly_partial_trace_ids(&self, spans: &[SpanRecord]) -> Vec<String> {
        spans
            .iter()
            .map(|span| span.trace_id.as_str())
            .filter(|id| self.retirement_history.may_contain(id))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    fn evict(&mut self, index: usize, capacity: usize) {
        if let Some(trace) = self.traces.remove(index) {
            self.span_count -= trace.len();
            self.retention.evicted_traces += 1;
            self.retention.incomplete = true;
            self.retire(trace[0].trace_id.clone(), capacity);
        }
    }

    fn retire(&mut self, id: String, capacity: usize) {
        if capacity == 0 || self.retired.contains(&id) {
            return;
        }
        if self.retired.len() == capacity
            && let Some(forgotten) = self.retired.pop_front()
        {
            self.retirement_history.remember(&forgotten);
        }
        self.retired.push_back(id);
    }
}

fn conversations_in(trace: &[SpanRecord]) -> BTreeMap<&str, u64> {
    let mut conversations = BTreeMap::<_, u64>::new();
    for span in trace.iter().filter(|span| span.category.is_request()) {
        let latest = conversations
            .entry(span.conversation_id.as_str())
            .or_default();
        *latest = (*latest).max(span.start_unix_us);
    }
    conversations
}

const fn interval(span: &SpanRecord) -> (u64, u64) {
    (
        span.start_unix_us,
        span.start_unix_us.saturating_add(span.inclusive_us),
    )
}

fn union(mut intervals: Vec<(u64, u64)>) -> u64 {
    intervals.sort_unstable();
    let mut total = 0_u64;
    let mut end = 0;
    for (start, next_end) in intervals {
        total = total.saturating_add(next_end.saturating_sub(start.max(end)));
        end = end.max(next_end);
    }
    total
}

fn summarize(mut spans: Vec<SpanRecord>, page: TracePage, retention: Retention) -> Timeline {
    let mut timeline = Timeline {
        total: spans.len(),
        retention,
        ..Timeline::default()
    };
    summarize_requests(&spans, &mut timeline);
    let mut children = child_intervals(&spans);
    for span in &mut spans {
        let (start, end) = interval(span);
        let overlap = children
            .remove(&(span.trace_id.clone(), span.span_id.clone()))
            .unwrap_or_default()
            .into_iter()
            .map(|(left, right)| (start.max(left), end.min(right)))
            .collect();
        span.exclusive_us = span.inclusive_us.saturating_sub(union(overlap));
        let totals = timeline.category_totals.entry(span.category).or_default();
        totals.inclusive_us = totals.inclusive_us.saturating_add(span.inclusive_us);
        totals.exclusive_us = totals.exclusive_us.saturating_add(span.exclusive_us);
    }
    spans.sort_unstable_by(|left, right| {
        (left.start_unix_us, &left.span_id).cmp(&(right.start_unix_us, &right.span_id))
    });
    timeline.spans = spans
        .into_iter()
        .skip(page.offset)
        .take(page.limit)
        .collect();
    timeline
}

/// Child intervals keyed by `(trace_id, parent_span_id)`.
type ChildIntervals = BTreeMap<(String, String), Vec<(u64, u64)>>;

fn child_intervals(spans: &[SpanRecord]) -> ChildIntervals {
    let mut children = BTreeMap::<_, Vec<_>>::new();
    for span in spans {
        if let Some(parent) = &span.parent_span_id {
            children
                .entry((span.trace_id.clone(), parent.clone()))
                .or_default()
                .push(interval(span));
        }
    }
    children
}

fn summarize_requests(spans: &[SpanRecord], timeline: &mut Timeline) {
    let mut requests = Vec::new();
    let local = spans
        .iter()
        .map(|span| (span.trace_id.as_str(), span.span_id.as_str()))
        .collect::<std::collections::BTreeSet<_>>();
    for span in spans.iter().filter(|span| span.category.is_request()) {
        timeline.requests += 1;
        timeline.correlation_incomplete |= span.parent_span_id.is_none();
        timeline.incomplete_requests += usize::from(span.status == SpanStatus::Incomplete);
        timeline.requests_with_remote_parent += usize::from(span.attributes.remote_parent_supplied);
        requests.push(interval(span));
        if span
            .parent_span_id
            .as_ref()
            .is_some_and(|parent| local.contains(&(span.trace_id.as_str(), parent.as_str())))
        {
            timeline.requests_with_retained_parent += 1;
        }
    }
    if let (Some(start), Some(end)) = (
        requests.iter().map(|&(start, _)| start).min(),
        requests.iter().map(|&(_, end)| end).max(),
    ) {
        timeline.observed_us = union(requests);
        timeline.unobserved_us = (end - start).saturating_sub(timeline.observed_us);
    }
}

struct RequestSpans {
    root: SpanRecord,
    start: Instant,
    children: Vec<SpanRecord>,
    overflow: u64,
}

impl RequestSpans {
    fn open(
        local: Option<&LocalParent>,
        start: Instant,
        inputs: &RequestInputs<'_>,
    ) -> (TraceSpan, Arc<Mutex<Self>>) {
        let category = inputs.category;
        let (instrument, parent) = local.map_or_else(
            || TraceSpan::request(category, inputs.http_parent.as_ref()),
            |local| (local.span.child(category), Some(local.span.identity())),
        );
        let conversation = local
            .map(|local| local.conversation_id.as_str())
            .or(inputs.conversation);
        let mut root = root_span(
            category,
            &instrument.identity(),
            parent.as_ref(),
            conversation,
        );
        root.start_unix_us = wall_us().saturating_sub(micros(start.elapsed()));
        root.attributes.remote_parent_supplied = local.is_none() && inputs.http_parent.is_some();
        let spans = Self {
            root,
            start,
            children: Vec::new(),
            overflow: 0,
        };
        (instrument, Arc::new(Mutex::new(spans)))
    }

    fn finish(&mut self, status: SpanStatus, http_status: Option<u16>) {
        if self.root.status == SpanStatus::Incomplete {
            self.root.status = status;
            self.root.attributes.http_status = http_status;
            self.root.inclusive_us = micros(self.start.elapsed());
        }
    }
}

// Praxis invokes this callback when it synthesizes a fatal proxy response.
// Keep any installed formatter and preserve the stock Problem Details shape.
struct TraceErrorFormatter {
    spans: Arc<Mutex<RequestSpans>>,
    original: Option<ErrorResponseFormatterHandle>,
}

impl ErrorResponseFormatter for TraceErrorFormatter {
    fn format(&self, context: &ErrorResponseContext<'_>) -> FormattedErrorResponse {
        lock(&self.spans).finish(http_status(context.status), Some(context.status));
        if let Some(original) = &self.original {
            return original.format(context);
        }
        let title = http::StatusCode::from_u16(context.status)
            .ok()
            .and_then(|status| status.canonical_reason())
            .unwrap_or("Proxy Error");
        FormattedErrorResponse::new(
            serde_json::json!({
                "type": "about:blank",
                "title": title,
                "status": context.status,
                "detail": context.message,
            })
            .to_string(),
            http::HeaderValue::from_static("application/problem+json"),
        )
    }
}

/// Context and instrumentation associated with a retained span.
#[derive(Clone)]
struct TraceSpan {
    tracing: tracing::Span,
    context: Context,
    local_sdk: bool,
}

impl TraceSpan {
    fn start(
        category: SpanCategory,
        tracing_parent: Option<&tracing::Span>,
        parent: &Context,
        link: Option<&SpanContext>,
    ) -> Self {
        let span = tracing::info_span!(
            parent: tracing_parent.and_then(tracing::Span::id),
            "wanaku.operation",
            "otel.name" = category.name(),
        );
        if parent.span().span_context().is_valid() {
            let _ = span.set_parent(parent.clone());
        }
        if let Some(link) = link {
            span.add_link(link.clone());
        }
        Self::with_context(span, category, parent)
    }

    fn request(
        category: SpanCategory,
        http_parent: Option<&Context>,
    ) -> (Self, Option<SpanContext>) {
        let current = tracing::Span::current();
        let empty = Context::new();
        let remote = http_parent.unwrap_or(&empty);
        let remote_identity = || http_parent.map(|parent| parent.span().span_context().clone());
        if current
            .metadata()
            .is_some_and(|meta| meta.name() == PRAXIS_REQUEST_SPAN)
        {
            (
                Self::with_context(current, category, remote),
                remote_identity(),
            )
        } else {
            // Praxis enters a DEBUG filter span around this hook and does
            // not expose the enclosing HTTP span in its filter context.
            let active = current.context();
            let identity = active.span().span_context().clone();
            if identity.is_valid() {
                (
                    Self::start(category, Some(&current), &active, None),
                    Some(identity),
                )
            } else {
                (
                    Self::with_context(tracing::Span::none(), category, remote),
                    remote_identity(),
                )
            }
        }
    }

    fn with_context(span: tracing::Span, category: SpanCategory, parent: &Context) -> Self {
        let context = span.context();
        if context.span().span_context().is_valid() {
            return Self {
                tracing: span,
                context,
                local_sdk: false,
            };
        }

        // Praxis 0.8 installs no OTel layer without an OTLP endpoint. Use a local
        // SDK without a processor so retention and MCP propagation still share IDs.
        static TRACER: std::sync::LazyLock<(SdkTracerProvider, SdkTracer)> =
            std::sync::LazyLock::new(|| {
                let provider = SdkTracerProvider::builder()
                    .with_sampler(Sampler::ParentBased(Box::new(Sampler::AlwaysOff)))
                    .build();
                let tracer = provider.tracer("wanaku");
                (provider, tracer)
            });
        let context = parent.with_span(TRACER.1.start_with_context(category.name(), parent));
        Self {
            tracing: span,
            context,
            local_sdk: true,
        }
    }

    fn child(&self, category: SpanCategory) -> Self {
        Self::start(category, Some(&self.tracing), &self.context, None)
    }

    fn identity(&self) -> SpanContext {
        self.context.span().span_context().clone()
    }

    fn finish(&self, status: SpanStatus) {
        if !self.local_sdk
            && self
                .tracing
                .metadata()
                .is_some_and(|meta| meta.name() == PRAXIS_REQUEST_SPAN)
        {
            return;
        }
        if status != SpanStatus::Ok {
            let status = opentelemetry::trace::Status::error(format!("{status:?}"));
            self.tracing.set_status(status.clone());
            if self.local_sdk {
                self.context.span().set_status(status);
            }
        }
        if self.local_sdk {
            self.context.span().end();
        }
    }

    fn propagation(&self, mut meta: Map<String, Value>) -> Map<String, Value> {
        let mut headers = http::HeaderMap::new();
        praxis_core::trace_context::inject_context(&mut headers, &self.context);
        meta.remove("traceparent");
        meta.remove("tracestate");
        for (name, value) in headers.iter() {
            if let Ok(value) = value.to_str() {
                meta.insert(name.as_str().to_owned(), Value::String(value.to_owned()));
            }
        }
        meta
    }
}

/// Explicit context for an MCP request made inside a traced WASM invocation.
#[derive(Clone)]
pub struct LocalParent {
    span: TraceSpan,
    baggage: Map<String, Value>,
    conversation_id: String,
    generation: u64,
}

/// Trace inputs that one request carries.
struct RequestInputs<'a> {
    category: SpanCategory,
    headers: &'a http::HeaderMap,
    meta: Option<&'a Value>,
    conversation: Option<&'a str>,
    http_parent: Option<Context>,
}

pub struct RequestTrace {
    store: TraceStore,
    local: bool,
    generation: u64,
    spans: Arc<Mutex<RequestSpans>>,
    instrument: TraceSpan,
    baggage: Map<String, Value>,
}

impl RequestTrace {
    pub fn start(
        ctx: &mut HttpFilterContext<'_>,
        category: SpanCategory,
        mcp: Option<&Value>,
        fallback: Option<&str>,
    ) {
        let Some(store) = ctx.extensions.get::<TraceStore>().cloned() else {
            return;
        };
        let request = ctx.request;
        let headers = &request.headers;
        let inputs = RequestInputs {
            category,
            headers,
            meta: mcp.and_then(|body| body.pointer("/params/_meta")),
            conversation: headers
                .get("x-conversation-id")
                .and_then(|value| value.to_str().ok())
                .and_then(conversation_id)
                .or_else(|| fallback.and_then(conversation_id)),
            http_parent: praxis_core::trace_context::extract_remote_context(headers),
        };
        if let Some(trace) = ctx.extensions.get_mut::<Self>() {
            if !trace.local && (mcp.is_some() || fallback.is_some()) {
                trace.enrich(&inputs);
            }
            return;
        }
        let trace = Self::open(&mut ctx.extensions, store, ctx.request_start, &inputs);
        ctx.extensions.insert(trace);
    }

    fn open(
        extensions: &mut RequestExtensions,
        store: TraceStore,
        start: Instant,
        inputs: &RequestInputs<'_>,
    ) -> Self {
        let local = extensions.remove::<LocalParent>();
        let generation = local.as_ref().map_or_else(
            || lock(&store.state).generation,
            |context| context.generation,
        );
        let (instrument, spans) = RequestSpans::open(local.as_ref(), start, inputs);
        if store.capacity > 0 {
            let original = extensions.remove::<ErrorResponseFormatterHandle>();
            extensions.insert(ErrorResponseFormatterHandle::new(TraceErrorFormatter {
                spans: Arc::clone(&spans),
                original,
            }));
        }
        let baggage = local.as_ref().map_or_else(
            || baggage(inputs.meta, inputs.headers),
            |local| local.baggage.clone(),
        );
        let mut trace = Self {
            store,
            local: local.is_some(),
            generation,
            spans,
            instrument,
            baggage,
        };
        if !trace.local && inputs.meta.is_some() {
            trace.enrich(inputs);
        }
        trace
    }

    fn enrich(&mut self, inputs: &RequestInputs<'_>) {
        self.baggage = baggage(inputs.meta, inputs.headers);
        let spans = Arc::clone(&self.spans);
        let mut state = lock(&spans);
        let root = &mut state.root;
        if let Some(parent) = inputs.meta.and_then(mcp_context) {
            self.adopt_mcp_parent(root, &parent, inputs.http_parent.as_ref());
        }
        root.conversation_id = inputs.conversation.unwrap_or(&root.trace_id).to_owned();
    }

    fn adopt_mcp_parent(
        &mut self,
        root: &mut SpanRecord,
        parent: &Context,
        http_parent: Option<&Context>,
    ) {
        let identity = parent.span().span_context().clone();
        let same_parent = http_parent.is_some_and(|http| {
            let span = http.span();
            let http = span.span_context();
            http.trace_id() == identity.trace_id() && http.span_id() == identity.span_id()
        });
        if same_parent {
            return;
        }
        // The Praxis HTTP span is already active when the MCP body arrives.
        let link = if self.instrument.local_sdk {
            http_parent.map(|http| http.span().span_context().clone())
        } else {
            Some(self.instrument.identity())
        };
        let instrument = TraceSpan::start(root.category, None, parent, link.as_ref());
        if let Some(link) = link {
            root.links.push(SpanLink {
                trace_id: link.trace_id().to_string(),
                span_id: link.span_id().to_string(),
            });
        }
        let context = instrument.identity();
        root.trace_id = context.trace_id().to_string();
        root.span_id = context.span_id().to_string();
        root.parent_span_id = Some(identity.span_id().to_string());
        root.attributes.remote_parent_supplied = true;
        self.instrument = instrument;
    }

    pub fn child(ctx: &HttpFilterContext<'_>, category: SpanCategory) -> Option<Span> {
        let trace = ctx.extensions.get::<Self>()?;
        Some(Span::new(&trace.spans, &trace.instrument, category))
    }

    pub fn local_parent(ctx: &HttpFilterContext<'_>, span: Option<&Span>) -> Option<LocalParent> {
        let trace = ctx.extensions.get::<Self>()?;
        Some(LocalParent {
            span: span
                .map_or(&trace.instrument, |span| &span.instrument)
                .clone(),
            baggage: trace.baggage.clone(),
            conversation_id: lock(&trace.spans).root.conversation_id.clone(),
            generation: trace.generation,
        })
    }

    pub fn forward_meta(ctx: &HttpFilterContext<'_>) -> Map<String, Value> {
        ctx.extensions.get::<Self>().map_or_else(Map::new, |trace| {
            trace.instrument.propagation(trace.baggage.clone())
        })
    }

    /// Record a transport-level failure delivered outside the response filters.
    pub fn deferred_status(&self, status: u16) {
        if (400..=599).contains(&status) {
            self.status(http_status(status), Some(status));
        }
    }

    pub fn response_status(&self, status: u16) {
        let mut state = lock(&self.spans);
        if state.root.status == SpanStatus::Incomplete {
            state.root.attributes.http_status = Some(status);
        }
    }

    pub fn complete_response(&self) {
        let code = lock(&self.spans).root.attributes.http_status;
        if let Some(code) = code {
            self.status(http_status(code), Some(code));
        }
    }

    fn status(&self, status: SpanStatus, http_status: Option<u16>) {
        lock(&self.spans).finish(status, http_status);
    }

    pub fn terminal(ctx: &HttpFilterContext<'_>, action: &Result<FilterAction, FilterError>) {
        let Some(trace) = ctx.extensions.get::<Self>() else {
            return;
        };
        if let Some(status) = action_status(action) {
            let http_status = match action {
                Ok(FilterAction::Reject(response)) => Some(response.status),
                _ => None,
            };
            trace.status(status, http_status);
        }
    }
}

impl Drop for RequestTrace {
    fn drop(&mut self) {
        let mut state = lock(&self.spans);
        self.instrument.finish(state.root.status);
        if self.store.capacity == 0 {
            return;
        }
        if state.root.status == SpanStatus::Incomplete {
            state.root.inclusive_us = micros(state.start.elapsed());
        }
        let mut batch = std::mem::take(&mut state.children);
        batch.push(state.root.clone());
        self.store.retain(self.generation, batch, state.overflow);
    }
}

fn root_span(
    category: SpanCategory,
    identity: &SpanContext,
    parent: Option<&SpanContext>,
    conversation: Option<&str>,
) -> SpanRecord {
    let trace_id = identity.trace_id().to_string();
    SpanRecord {
        conversation_id: conversation.unwrap_or(&trace_id).to_owned(),
        trace_id,
        request_id: new_request_id(),
        span_id: identity.span_id().to_string(),
        parent_span_id: parent.map(|parent| parent.span_id().to_string()),
        links: Vec::new(),
        name: category.name().to_owned(),
        category,
        start_unix_us: 0,
        inclusive_us: 0,
        exclusive_us: 0,
        status: SpanStatus::Incomplete,
        attributes: SpanAttributes::default(),
    }
}

fn action_status(action: &Result<FilterAction, FilterError>) -> Option<SpanStatus> {
    match action {
        Err(_) => Some(SpanStatus::Error),
        Ok(FilterAction::Reject(response)) => {
            let mut status = http_status(response.status);
            if let Some(body) = &response.body
                && let Ok(value) = serde_json::from_slice::<Value>(body)
            {
                if value.get("error").is_some() {
                    status = match value.pointer("/error/data/kind").and_then(Value::as_str) {
                        Some("timeout") => SpanStatus::Timeout,
                        Some("denied") => SpanStatus::Rejected,
                        _ if matches!(
                            value.pointer("/error/code").and_then(Value::as_i64),
                            Some(-32001 | -32002 | -32003 | -32004)
                        ) =>
                        {
                            SpanStatus::Rejected
                        }
                        _ => SpanStatus::Error,
                    };
                } else if value.pointer("/result/isError").and_then(Value::as_bool) == Some(true) {
                    status = SpanStatus::Error;
                }
            }
            Some(status)
        }
        Ok(_) => None,
    }
}

pub const fn http_status(code: u16) -> SpanStatus {
    match code {
        408 | 504 => SpanStatus::Timeout,
        400..=499 => SpanStatus::Rejected,
        500..=599 => SpanStatus::Error,
        _ => SpanStatus::Ok,
    }
}

pub struct Span {
    spans: Arc<Mutex<RequestSpans>>,
    instrument: TraceSpan,
    parent: String,
    category: SpanCategory,
    start: Instant,
    status: SpanStatus,
    component: Option<String>,
}

impl Span {
    fn new(spans: &Arc<Mutex<RequestSpans>>, parent: &TraceSpan, category: SpanCategory) -> Self {
        Self {
            spans: Arc::clone(spans),
            instrument: parent.child(category),
            parent: parent.identity().span_id().to_string(),
            category,
            start: Instant::now(),
            status: SpanStatus::Incomplete,
            component: None,
        }
    }

    /// Enter this operation's tracing and OpenTelemetry contexts on each poll.
    pub fn instrument<F: Future>(
        span: Option<&Self>,
        future: F,
    ) -> impl Future<Output = F::Output> + use<F> {
        let (tracing, context) = span.map_or_else(
            || (tracing::Span::current(), Context::current()),
            |span| {
                (
                    span.instrument.tracing.clone(),
                    span.instrument.context.clone(),
                )
            },
        );
        future.with_context(context).instrument(tracing)
    }

    pub fn with_component(mut self, name: &str) -> Self {
        self.component = conversation_id(name).map(str::to_owned);
        self
    }

    pub fn child(&self, category: SpanCategory) -> Self {
        Self::new(&self.spans, &self.instrument, category)
    }

    pub fn propagation(&self, meta: Map<String, Value>) -> Map<String, Value> {
        self.instrument.propagation(meta)
    }

    pub fn finish(mut self, status: SpanStatus) {
        self.status = status;
    }

    pub fn finish_result<T, E>(self, result: &Result<T, E>) {
        self.finish(if result.is_ok() {
            SpanStatus::Ok
        } else {
            SpanStatus::Error
        });
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        self.instrument.finish(self.status);
        let mut spans = lock(&self.spans);
        if spans.children.len() >= REQUEST_SPAN_LIMIT - 1 {
            spans.overflow = spans.overflow.saturating_add(1);
            return;
        }
        let root = &spans.root;
        let identity = self.instrument.identity();
        let span = SpanRecord {
            conversation_id: root.conversation_id.clone(),
            trace_id: identity.trace_id().to_string(),
            request_id: root.request_id.clone(),
            span_id: identity.span_id().to_string(),
            parent_span_id: Some(std::mem::take(&mut self.parent)),
            links: Vec::new(),
            name: self.category.name().to_owned(),
            category: self.category,
            start_unix_us: root
                .start_unix_us
                .saturating_add(micros(self.start.duration_since(spans.start))),
            inclusive_us: micros(self.start.elapsed()),
            exclusive_us: 0,
            status: self.status,
            attributes: SpanAttributes {
                component: self.component.take(),
                ..SpanAttributes::default()
            },
        };
        spans.children.push(span);
    }
}

fn micros(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

fn wall_us() -> u64 {
    micros(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default(),
    )
}

fn combined_header(headers: &http::HeaderMap, name: &str, limit: usize) -> Option<String> {
    let mut result = String::new();
    for value in headers.get_all(name) {
        let value = value.to_str().ok()?;
        if result.len() + value.len() + usize::from(!result.is_empty()) > limit {
            return None;
        }
        if !result.is_empty() {
            result.push(',');
        }
        result.push_str(value);
    }
    (!result.is_empty()).then_some(result)
}

fn mcp_context(meta: &Value) -> Option<Context> {
    let mut headers = http::HeaderMap::new();
    for (name, limit) in [("traceparent", 256), ("tracestate", 512)] {
        if let Some(value) = bounded_meta(meta, name, limit)
            .and_then(|value| http::HeaderValue::from_str(value).ok())
        {
            headers.insert(http::HeaderName::from_static(name), value);
        }
    }
    praxis_core::trace_context::extract_remote_context(&headers)
}

fn bounded_meta<'a>(meta: &'a Value, name: &str, limit: usize) -> Option<&'a str> {
    meta.get(name)
        .and_then(Value::as_str)
        .filter(|value| value.len() <= limit && meta_safe(value))
}

fn baggage(meta: Option<&Value>, headers: &http::HeaderMap) -> Map<String, Value> {
    let value = meta
        .and_then(|meta| bounded_meta(meta, "baggage", 8192))
        .map(str::to_owned)
        .or_else(|| combined_header(headers, "baggage", 8192));
    value
        .into_iter()
        .map(|value| ("baggage".to_owned(), Value::String(value)))
        .collect()
}

fn meta_safe(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| byte == b'\t' || (32..=126).contains(&byte))
}

#[cfg(test)]
mod tests {
    use super::{TraceStore, mcp_context, summarize};
    use wanaku_types::trace::{
        ConversationFilter, Retention, SpanAttributes, SpanCategory, SpanRecord, SpanStatus,
        TimelineQuery, TracePage,
    };

    const PAGE: TracePage = TracePage {
        offset: 0,
        limit: 100,
    };

    fn record(
        id: &str,
        parent: Option<&str>,
        category: SpanCategory,
        start: u64,
        duration: u64,
    ) -> SpanRecord {
        SpanRecord {
            conversation_id: "conversation".to_owned(),
            trace_id: "trace".to_owned(),
            request_id: "request".to_owned(),
            span_id: id.to_owned(),
            parent_span_id: parent.map(str::to_owned),
            links: Vec::new(),
            name: category.name().to_owned(),
            category,
            start_unix_us: start,
            inclusive_us: duration,
            exclusive_us: 0,
            status: SpanStatus::Ok,
            attributes: SpanAttributes::default(),
        }
    }

    #[test]
    fn overlapping_children_use_their_union_and_totals_precede_pagination() {
        let validate = SpanCategory::SchemaValidation;
        let spans = vec![
            record("request", None, SpanCategory::McpRequest, 10, 100),
            record("eval", Some("request"), SpanCategory::Evaluator, 20, 60),
            record("llm", Some("eval"), SpanCategory::EvaluatorLlm, 25, 25),
            record("validate", Some("eval"), validate, 45, 25),
            record("wasm", Some("request"), SpanCategory::WasmAction, 70, 20),
            record("next", None, SpanCategory::InferenceRequest, 130, 20),
        ];
        let first_two = TracePage {
            offset: 0,
            limit: 2,
        };
        let timeline = summarize(spans, first_two, Retention::default());
        assert_eq!(timeline.total, 6);
        assert_eq!(timeline.spans.len(), 2);
        assert_eq!(timeline.spans[0].exclusive_us, 30);
        assert_eq!(timeline.spans[1].exclusive_us, 15);
        assert_eq!(
            timeline.category_totals[&SpanCategory::EvaluatorLlm].inclusive_us,
            25
        );
        assert_eq!(timeline.observed_us, 120);
        assert_eq!(timeline.unobserved_us, 20);
        assert!(timeline.correlation_incomplete);
    }

    #[test]
    fn resurrected_trace_is_flagged_after_exact_retirement_rollover() {
        let store = TraceStore::new(1);
        let mut span = record("a", None, SpanCategory::McpRequest, 0, 10);
        for id in ["trace", "newer", "newest", "trace"] {
            span.trace_id = id.to_owned();
            store.retain(0, vec![span.clone()], 0);
        }
        let second = TracePage {
            offset: 1,
            limit: 1,
        };
        for query in [
            TimelineQuery::Trace("trace"),
            TimelineQuery::Conversation("conversation"),
        ] {
            let timeline = store.timeline(query, second).unwrap();
            assert!(timeline.spans.is_empty());
            assert_eq!(timeline.possibly_partial_trace_ids, ["trace"]);
        }

        store.clear();
        store.retain(1, vec![span], 0);
        assert!(
            store
                .timeline(TimelineQuery::Trace("trace"), PAGE)
                .unwrap()
                .possibly_partial_trace_ids
                .is_empty()
        );
    }

    #[test]
    fn trace_retention_is_atomic_and_clear_discards_in_flight_requests() {
        let store = TraceStore::new(3);
        let parent = record("a", None, SpanCategory::McpRequest, 10, 10);
        let child = record("b", Some("a"), SpanCategory::ToolResolution, 12, 2);
        store.retain(0, vec![child.clone(), parent.clone()], 0);

        let mut other = parent.clone();
        other.trace_id = "other".to_owned();
        store.retain(0, vec![other.clone()], 0);
        let mut newest = other;
        newest.trace_id = "newest".to_owned();
        store.retain(0, vec![newest.clone()], 0);
        assert!(
            store
                .timeline(TimelineQuery::Trace("trace"), PAGE)
                .is_none()
        );
        store.retain(0, vec![child, parent], 0);
        let page = store.conversations(PAGE, ConversationFilter::default());
        assert_eq!(page.conversations[0].trace_count, 2);
        assert_eq!(page.retention.evicted_traces, 1);
        assert_eq!(page.retention.dropped_spans, 2);
        assert!(page.retention.incomplete);

        store.clear();
        store.retain(0, vec![newest], 0);
        let page = store.conversations(PAGE, ConversationFilter::default());
        assert_eq!(page.total, 0);
        assert!(!page.retention.incomplete);
    }

    #[test]
    fn overflowing_trace_removes_its_earlier_requests_as_a_unit() {
        let store = TraceStore::new(3);
        let first = record("a", None, SpanCategory::McpRequest, 0, 10);
        let second = record("b", None, SpanCategory::McpRequest, 20, 10);
        store.retain(0, vec![first], 0);
        store.retain(0, vec![second], 3);
        let page = store.conversations(PAGE, ConversationFilter::default());
        assert_eq!(page.total, 0);
        assert_eq!(page.retention.evicted_traces, 1);
        assert_eq!(page.retention.dropped_spans, 4);
    }

    #[test]
    fn evaluator_reject_malformed_is_a_rejection() {
        let response = praxis_filter::Rejection::status(200)
            .with_body(r#"{"jsonrpc":"2.0","error":{"code":-32002,"message":"malformed"},"id":1}"#);
        let action = Ok(praxis_filter::FilterAction::Reject(response));
        assert_eq!(super::action_status(&action), Some(SpanStatus::Rejected));
    }

    #[test]
    fn mcp_uses_the_praxis_context_parser() {
        let valid = serde_json::json!({"traceparent": "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"});
        assert!(mcp_context(&valid).is_some());
        let invalid = serde_json::json!({"traceparent": "00-00000000000000000000000000000000-00f067aa0ba902b7-01"});
        assert!(mcp_context(&invalid).is_none());
    }

    #[test]
    fn request_overlap_and_local_parent_coverage_are_calculated_independently() {
        let first = record("first", None, SpanCategory::InferenceRequest, 10, 80);
        let mut second = record("second", Some("first"), SpanCategory::McpRequest, 50, 80);
        second.attributes.remote_parent_supplied = true;
        let timeline = summarize(vec![first, second], PAGE, Retention::default());
        assert_eq!(timeline.observed_us, 120);
        assert_eq!(timeline.unobserved_us, 0);
        assert_eq!(timeline.requests_with_remote_parent, 1);
        assert_eq!(timeline.requests_with_retained_parent, 1);
        assert_eq!(timeline.spans[0].exclusive_us, 40);
    }
}
