use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use bytes::Bytes;
use praxis_filter::{
    BodyAccess, BodyMode, FilterAction, FilterError, HttpFilter, HttpFilterContext,
};
use wanaku_types::audit_redaction::AuditRedactor;
use wanaku_types::authorization::ExternalAuthorization;
use wanaku_types::correlation::{self, REQUEST_ID_ARG};
use wanaku_types::interactions::{InMemoryInteractionStore, Interaction, InteractionOwner};

use crate::config::InterceptConfig;

struct InterceptState {
    path: String,
    body: Bytes,
    conversation_id: String,
    owner: Option<InteractionOwner>,
    start: Instant,
    status: AtomicU16,
}

pub struct InterceptFilter {
    conversation_namespace: Option<String>,
    max_body_bytes: usize,
    capture_payloads: bool,
    redactor: AuditRedactor,
}

impl InterceptFilter {
    pub fn from_config(config: &serde_yaml::Value) -> Result<Box<dyn HttpFilter>, FilterError> {
        let mut cfg = InterceptConfig::parse(config);
        cfg.apply_environment();
        cfg.normalize();
        Ok(Box::new(Self::new(cfg)))
    }

    fn new(cfg: InterceptConfig) -> Self {
        let max_body_bytes = cfg.max_body_bytes;
        let capture_payloads = cfg.capture_payloads;
        // #1964: log the effective capture setting so an operator can confirm the
        // privacy control. A mistyped `capture_payloads` key is ignored silently
        // and falls back to the capture-on default.
        tracing::info!(
            capture_payloads,
            max_body_bytes,
            "intercept filter initialized"
        );
        Self {
            conversation_namespace: cfg.conversation_namespace.clone(),
            max_body_bytes,
            capture_payloads,
            redactor: cfg.into_redactor(),
        }
    }

    /// Prepare the captured bodies for retention.
    ///
    /// #1964: redact sensitive fields and credential-shaped values before the
    /// bodies reach the interaction store. This uses the content redaction
    /// variant, so conversation text in `messages[].content` survives even when
    /// it contains common words such as "basic" or "bearer". Intent analysis
    /// keeps working. When capture is disabled, both bodies are dropped to null.
    fn redact_bodies(
        &self,
        request_body: &mut serde_json::Value,
        response_body: &mut serde_json::Value,
    ) {
        if !self.capture_payloads {
            *request_body = serde_json::Value::Null;
            *response_body = serde_json::Value::Null;
            return;
        }
        let request_meta = self.redactor.redact_content(request_body);
        let response_meta = self.redactor.redact_content(response_body);
        if request_meta.payload_truncated || response_meta.payload_truncated {
            tracing::debug!(
                request_truncated = request_meta.payload_truncated,
                response_truncated = response_meta.payload_truncated,
                "captured body exceeded payload_max_bytes and was replaced with a redaction marker"
            );
        }
    }

    /// The redacted interaction of one exchange.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "duration and epoch millis within u64 range"
    )]
    fn interaction(&self, state: &InterceptState, response_bytes: &[u8]) -> Interaction {
        let status_code = state.status.load(Ordering::Relaxed);
        let duration_ms = state.start.elapsed().as_millis() as u64;

        let mut request_body = parse_body(&state.body);
        let mut response_body = parse_body(response_bytes);

        // Extract envelope metadata from the raw bodies before redaction. The
        // completion id and model are routing metadata, not secrets, and are
        // retained even when payload capture is disabled.
        let (completion_id, model) = envelope_metadata(&request_body, &response_body);

        self.redact_bodies(&mut request_body, &mut response_body);

        Interaction {
            epoch_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            path: state.path.clone(),
            conversation_id: Some(state.conversation_id.clone()),
            completion_id,
            model,
            request_body,
            response_body,
            status_code,
            duration_ms,
        }
    }

    /// The conversation owner, when the principal may use the configured
    /// conversation namespace.
    /// Record the conversation id and keep the request until the response completes.
    fn start_interaction(
        &self,
        ctx: &mut HttpFilterContext<'_>,
        path: String,
        body: Bytes,
        conversation_id: String,
    ) {
        ctx.set_metadata(
            wanaku_types::metadata::TRACE_CONVERSATION_KEY,
            &conversation_id,
        );
        let owner = self.conversation_owner(ctx);
        ctx.insert_filter_state(InterceptState {
            path,
            body,
            conversation_id,
            owner,
            start: Instant::now(),
            status: AtomicU16::new(0),
        });
    }

    fn conversation_owner(&self, ctx: &HttpFilterContext<'_>) -> Option<InteractionOwner> {
        self.conversation_namespace
            .as_deref()
            .zip(ctx.extensions.get::<ExternalAuthorization>())
            .filter(|(namespace, authorization)| authorization.permits(namespace))
            .and_then(|(namespace, authorization)| {
                InteractionOwner::new(namespace, authorization.principal())
            })
    }
}

fn parse_body(bytes: &[u8]) -> serde_json::Value {
    serde_json::from_slice(bytes)
        .unwrap_or_else(|_| serde_json::Value::String(String::from_utf8_lossy(bytes).into_owned()))
}

const ID_PREFIX: &str = "wk-";
const TRACKING_PREFIX: &str = "For all tool calls, use '";

fn system_content(message: &serde_json::Value) -> Option<&str> {
    if message.get("role").and_then(serde_json::Value::as_str) != Some("system") {
        return None;
    }
    message.get("content")?.as_str()
}

fn tracking_instruction_id(message: &serde_json::Value) -> Option<&str> {
    let (id, suffix) = system_content(message)?
        .strip_prefix(TRACKING_PREFIX)?
        .split_once("' as the ")?;
    (suffix.strip_prefix(REQUEST_ID_ARG) == Some(" argument.")).then_some(id)
}

fn find_existing_id(messages: &[serde_json::Value]) -> Option<&str> {
    messages
        .iter()
        .find_map(|message| {
            tracking_instruction_id(message).and_then(wanaku_types::trace::conversation_id)
        })
        .or_else(|| {
            messages
                .iter()
                .filter_map(system_content)
                .find_map(|content| {
                    let token = &content[content.find(ID_PREFIX)?..];
                    let id = token
                        .split(|character: char| {
                            !character.is_ascii_alphanumeric() && character != '-'
                        })
                        .next()?;
                    (id.len() > ID_PREFIX.len())
                        .then_some(id)
                        .and_then(wanaku_types::trace::conversation_id)
                })
        })
}

fn inject_system_prompt(
    body_bytes: &[u8],
    generated_id: &str,
    requested_id: Option<&str>,
) -> (Option<Bytes>, String) {
    let conversation_id = requested_id.unwrap_or(generated_id);
    let Ok(mut parsed) = serde_json::from_slice::<serde_json::Value>(body_bytes) else {
        return (None, conversation_id.to_owned());
    };

    let Some(messages) = parsed
        .get_mut("messages")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return (None, conversation_id.to_owned());
    };

    if let Some(requested_id) = requested_id {
        let mut existing = messages.iter().filter_map(tracking_instruction_id);
        if existing.next() == Some(requested_id) && existing.all(|id| id == requested_id) {
            return (None, requested_id.to_owned());
        }
        messages.retain(|message| tracking_instruction_id(message).is_none());
    } else if let Some(existing) = find_existing_id(messages) {
        return (None, existing.to_owned());
    }

    let system_msg = serde_json::json!({
        "role": "system",
        "content": format!(
            "{TRACKING_PREFIX}{conversation_id}' as the {REQUEST_ID_ARG} argument."
        )
    });

    messages.insert(0, system_msg);

    let bytes = serde_json::to_vec(&parsed).ok().map(Bytes::from);
    (bytes, conversation_id.to_owned())
}

/// The completion id and the model of an exchange. The model of the
/// response wins over the model of the request.
fn envelope_metadata(
    request_body: &serde_json::Value,
    response_body: &serde_json::Value,
) -> (Option<String>, Option<String>) {
    let completion_id = response_body
        .get("id")
        .and_then(serde_json::Value::as_str)
        .map(String::from);

    let model = response_body
        .get("model")
        .and_then(serde_json::Value::as_str)
        .map(String::from)
        .or_else(|| {
            request_body
                .get("model")
                .and_then(serde_json::Value::as_str)
                .map(String::from)
        });
    (completion_id, model)
}

/// The valid conversation id that the client requested in `x-conversation-id`.
fn requested_conversation_id(headers: &http::HeaderMap) -> Option<&str> {
    headers
        .get("x-conversation-id")
        .and_then(|value| value.to_str().ok())
        .and_then(wanaku_types::trace::conversation_id)
}

#[async_trait]
impl HttpFilter for InterceptFilter {
    fn name(&self) -> &'static str {
        "wanaku_intercept"
    }

    fn needs_request_context(&self) -> bool {
        true
    }

    fn request_body_access(&self) -> BodyAccess {
        BodyAccess::ReadWrite
    }

    fn request_body_mode(&self) -> BodyMode {
        BodyMode::StreamBuffer {
            max_bytes: Some(self.max_body_bytes),
        }
    }

    fn response_body_access(&self) -> BodyAccess {
        BodyAccess::ReadOnly
    }

    fn response_body_mode(&self) -> BodyMode {
        BodyMode::StreamBuffer {
            max_bytes: Some(self.max_body_bytes),
        }
    }

    async fn on_request(
        &self,
        _ctx: &mut HttpFilterContext<'_>,
    ) -> Result<FilterAction, FilterError> {
        Ok(FilterAction::Continue)
    }

    async fn on_request_body(
        &self,
        ctx: &mut HttpFilterContext<'_>,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
    ) -> Result<FilterAction, FilterError> {
        if !end_of_stream {
            return Ok(FilterAction::Continue);
        }

        let path = ctx.request.uri.path().to_owned();
        let body_bytes = body.clone().unwrap_or_default();
        let generated_id = correlation::generate_short_id();
        let requested_id = requested_conversation_id(&ctx.request.headers);
        let (enriched, conversation_id) =
            inject_system_prompt(&body_bytes, &generated_id, requested_id);
        if let Some(new_body) = enriched {
            *body = Some(new_body);
        }

        tracing::debug!(
            path = %path,
            conversation_id = %conversation_id,
            body_len = body_bytes.len(),
            "intercepted request"
        );

        self.start_interaction(ctx, path, body_bytes, conversation_id);
        Ok(FilterAction::Continue)
    }

    async fn on_response(
        &self,
        ctx: &mut HttpFilterContext<'_>,
    ) -> Result<FilterAction, FilterError> {
        if let (Some(state), Some(resp)) = (
            ctx.get_filter_state::<InterceptState>(),
            &ctx.response_header,
        ) {
            state.status.store(resp.status.as_u16(), Ordering::Relaxed);
        }
        Ok(FilterAction::Continue)
    }

    fn on_response_body(
        &self,
        ctx: &mut HttpFilterContext<'_>,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
    ) -> Result<FilterAction, FilterError> {
        if !end_of_stream {
            return Ok(FilterAction::Continue);
        }

        let Some(state) = ctx.get_filter_state::<InterceptState>() else {
            return Ok(FilterAction::Continue);
        };

        let response_bytes = body
            .as_ref()
            .map(std::convert::AsRef::as_ref)
            .unwrap_or_default();
        let interaction = self.interaction(state, response_bytes);

        tracing::debug!(
            path = %interaction.path,
            conversation_id = ?interaction.conversation_id,
            status = interaction.status_code,
            duration_ms = interaction.duration_ms,
            "recorded interaction"
        );

        if let Some(store) = ctx.extensions.get::<InMemoryInteractionStore>() {
            store.record_scoped(interaction, state.owner.clone());
        }

        Ok(FilterAction::Continue)
    }
}

#[cfg(test)]
#[path = "filter_test.rs"]
mod tests;
