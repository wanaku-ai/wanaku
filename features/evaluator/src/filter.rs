use wanaku_infra::trace::{RequestTrace, Span};
use wanaku_types::trace::SpanCategory;

use crate::action::ActionResult;
use crate::config::EvaluationEngine;
use crate::outcome::{Allowance, EvaluatorFailure, Outcome, Skip};
use crate::scope::{AuthorizedScope, ToolCopyGrant};
use crate::state::EvaluatorState;
use bytes::Bytes;
use praxis_filter::{FilterAction, FilterError, HttpFilterContext};
use std::collections::HashMap;
use wanaku_infra::metrics::{GovernanceOutcome, MetricsStore, SkipReason};
use wanaku_infra::registry::RuntimeRegistry;
use wanaku_types::audit::{AuditCategory, AuditDecision, AuditEvent, AuditHandle, AuditStore};
use wanaku_types::governance::{AuditLevel, EnforcementMode, GovernanceConfig, GovernancePosture};
use wanaku_types::interactions::InMemoryInteractionStore;
use wanaku_types::mcp::McpContext;
use wanaku_types::metadata::VIRTUAL_NAMESPACE_METADATA_KEY;

wanaku_filters::body_filter_boilerplate!(EvaluatorFilter, "wanaku_evaluator");

impl EvaluatorFilter {
    async fn handle_body(
        &self,
        ctx: &mut HttpFilterContext<'_>,
        body: &mut Option<Bytes>,
    ) -> Result<FilterAction, FilterError> {
        let concrete = ctx
            .get_metadata(wanaku_types::NAMESPACE_METADATA_KEY)
            .unwrap_or(wanaku_types::registry::DEFAULT_NAMESPACE)
            .to_owned();
        let virtual_namespace = ctx
            .get_metadata(VIRTUAL_NAMESPACE_METADATA_KEY)
            .map(str::to_owned);
        let scopes: Vec<_> = match virtual_namespace {
            Some(virtual_namespace) if concrete.starts_with("virtual-ns/") => {
                vec![virtual_namespace]
            }
            Some(virtual_namespace) => vec![concrete, virtual_namespace],
            None => vec![concrete],
        };
        let scope = AuthorizedScope::from_request(ctx);
        let mut outcome = FilterAction::Continue;
        for namespace in scopes {
            let action = self.evaluate_scope(ctx, body, &namespace, &scope).await?;
            if matches!(outcome, FilterAction::Continue)
                && !matches!(action, FilterAction::Continue)
            {
                outcome = action;
            }
        }
        Ok(outcome)
    }

    async fn evaluate_scope(
        &self,
        ctx: &mut HttpFilterContext<'_>,
        body: &mut Option<Bytes>,
        namespace: &str,
        scope: &AuthorizedScope,
    ) -> Result<FilterAction, FilterError> {
        let Some(method) = request_method(ctx) else {
            return Ok(FilterAction::Continue);
        };
        let namespace = namespace.to_owned();
        let posture = ctx
            .extensions
            .get::<GovernanceConfig>()
            .cloned()
            .unwrap_or_default()
            .resolve(&namespace);
        let mut audit = RequestAudit::new(scope, &method, &namespace, &posture);
        if posture.mode == EnforcementMode::Disabled {
            tracing::warn!(namespace = %namespace, reason = ?posture.disabled_reason, "evaluator governance disabled");
            return finish(ctx, body, &audit, Outcome::Skipped(Skip::Disabled));
        }
        let selected = match select_evaluator(ctx, &mut audit) {
            Selection::Ungoverned => return Ok(FilterAction::Continue),
            Selection::Finished(outcome) => return finish(ctx, body, &audit, outcome),
            Selection::Selected(selected) => selected,
        };
        audit.evaluator = Some(&selected.evaluator.name);
        audit.engine = Some(&selected.evaluator.engine);
        if let Some(metrics) = ctx.extensions.get::<MetricsStore>() {
            metrics.record_trigger_match(true);
        }
        let outcome = Box::pin(run_selected(ctx, body, &audit, &selected)).await;
        finish(ctx, body, &audit, outcome)
    }
}

/// The MCP method of the request. A request without one is counted as a skip.
fn request_method(ctx: &HttpFilterContext<'_>) -> Option<String> {
    let method = ctx
        .get_metadata(wanaku_filters::MCP_METHOD_KEY)
        .map(str::to_owned);
    if method.is_none()
        && let Some(metrics) = ctx.extensions.get::<MetricsStore>()
    {
        metrics.record_skip(&SkipReason::MissingMethod);
    }
    method
}

/// The result of evaluator selection for one request scope.
enum Selection {
    /// Discovery or protocol traffic with no explicit evaluator.
    Ungoverned,
    /// Selection ended with an outcome that the filter records.
    Finished(Outcome),
    Selected(Box<SelectedEvaluator>),
}

/// The evaluator that matched a request, with the configuration snapshot it came from.
struct SelectedEvaluator {
    state: EvaluatorState,
    config: std::sync::Arc<crate::state::ActiveSnapshot>,
    evaluator: crate::config::EvaluatorDef,
}

/// Selects the evaluator of a request from one immutable configuration snapshot, and
/// records the snapshot revision in the audit.
fn select_evaluator(ctx: &HttpFilterContext<'_>, audit: &mut RequestAudit<'_>) -> Selection {
    let state = ctx.extensions.get::<EvaluatorState>().cloned();
    let config = state
        .as_ref()
        .and_then(|state| state.try_active_config().ok());
    let evaluator = config
        .as_ref()
        .and_then(|config| config.find_matching(audit.method, audit.namespace));
    // Discovery and protocol traffic require an explicit evaluator. Only
    // action methods inherit the fail-closed governance baseline.
    if !is_governed_method(audit.method) && evaluator.is_none() {
        return Selection::Ungoverned;
    }
    let (Some(state), Some(config)) = (state, config) else {
        return Selection::Finished(Outcome::Failure(EvaluatorFailure::StateUnavailable));
    };
    audit.revision = config.revision_id;
    if let Some(reason) = config.invalid_reason {
        return Selection::Finished(Outcome::Unavailable(reason));
    }
    let Some(evaluator) = evaluator else {
        if let Some(metrics) = ctx.extensions.get::<MetricsStore>() {
            metrics.record_trigger_match(false);
            metrics.record_skip(&SkipReason::Unmatched);
        }
        return Selection::Finished(Outcome::NoMatch);
    };
    Selection::Selected(Box::new(SelectedEvaluator {
        state,
        config,
        evaluator,
    }))
}

/// The request extensions and the compiled processor that an evaluation needs.
struct ExecutionInputs {
    registry: RuntimeRegistry,
    interactions: InMemoryInteractionStore,
    compiled: std::sync::Arc<crate::engine::CompiledEvaluator>,
}

fn execution_inputs(
    ctx: &HttpFilterContext<'_>,
    selected: &SelectedEvaluator,
) -> Result<ExecutionInputs, EvaluatorFailure> {
    let registry = ctx
        .extensions
        .get::<RuntimeRegistry>()
        .cloned()
        .ok_or(EvaluatorFailure::RegistryUnavailable)?;
    let interactions = ctx
        .extensions
        .get::<InMemoryInteractionStore>()
        .cloned()
        .ok_or(EvaluatorFailure::InteractionsUnavailable)?;
    let compiled = selected
        .config
        .get_compiled(&selected.evaluator.processor.path)
        .ok_or(EvaluatorFailure::ProcessorUnavailable)?;
    Ok(ExecutionInputs {
        registry,
        interactions,
        compiled,
    })
}

/// Skips external evaluation when the posture disables it, and gathers the execution inputs.
fn prepare_execution(
    ctx: &HttpFilterContext<'_>,
    audit: &RequestAudit<'_>,
    selected: &SelectedEvaluator,
) -> Result<ExecutionInputs, Outcome> {
    if skip_external(audit.posture, &selected.evaluator.engine) {
        return Err(Outcome::Skipped(Skip::ExternalEvaluationDisabled));
    }
    execution_inputs(ctx, selected).map_err(|failure| {
        let name = &selected.evaluator.name;
        selected.config.record_failure(name);
        if failure == EvaluatorFailure::ProcessorUnavailable
            && let Some(metrics) = ctx.extensions.get::<MetricsStore>()
        {
            metrics.record_wasm_not_found(name);
        }
        Outcome::Failure(failure)
    })
}

/// Runs the selected evaluator: the engine first, then the action processor.
async fn run_selected(
    ctx: &HttpFilterContext<'_>,
    body: &Option<Bytes>,
    audit: &RequestAudit<'_>,
    selected: &SelectedEvaluator,
) -> Outcome {
    let inputs = match prepare_execution(ctx, audit, selected) {
        Ok(inputs) => inputs,
        Err(outcome) => return outcome,
    };
    let request = RequestInputs::new(ctx, body, audit.scope, &selected.evaluator, &inputs);
    let processor = ProcessorRun {
        ctx,
        selected,
        inputs,
        schema: selected
            .config
            .get_compiled_schema(&selected.evaluator.name),
    };
    let evaluation = RequestTrace::child(ctx, SpanCategory::Evaluator)
        .map(|span| span.with_component(&selected.evaluator.name));
    let engine = Box::pin(processor.run_engine(audit, &request, evaluation.as_ref()));
    let llm_result = match engine.await {
        Ok(result) => result,
        Err(error) => {
            if let Some(span) = evaluation {
                span.finish(error.trace_status());
            }
            return Outcome::Failure(EvaluatorFailure::Engine(error));
        }
    };
    let eval_ctx = request.into_evaluation_context(audit, llm_result);
    Box::pin(processor.run(audit, eval_ctx, evaluation)).await
}

/// The parsed request data that the engine and the processor read.
struct RequestInputs {
    tool_name: Option<String>,
    raw_arguments: serde_json::Value,
    arguments: HashMap<String, String>,
    conversation_id: Option<String>,
    history: Vec<wanaku_types::interactions::Interaction>,
    tools: Vec<wanaku_types::registry::ToolEntry>,
}

impl RequestInputs {
    fn new(
        ctx: &HttpFilterContext<'_>,
        body: &Option<Bytes>,
        scope: &AuthorizedScope,
        evaluator: &crate::config::EvaluatorDef,
        inputs: &ExecutionInputs,
    ) -> Self {
        let raw_arguments = parse_raw_arguments(body);
        let arguments = string_arguments(&raw_arguments);
        let conversation_id = arguments
            .get(wanaku_types::correlation::REQUEST_ID_ARG)
            .cloned();
        let history = conversation_id
            .as_ref()
            .map(|id| scope.history(&inputs.interactions, id))
            .unwrap_or_default();
        let tools = if crate::evaluation::requires_tools(&evaluator.engine) {
            scope.tools(&inputs.registry)
        } else {
            Vec::new()
        };
        Self {
            tool_name: ctx
                .get_metadata(wanaku_filters::MCP_NAME_KEY)
                .map(str::to_owned),
            raw_arguments,
            arguments,
            conversation_id,
            history,
            tools,
        }
    }

    fn mcp_context<'a>(&'a self, method: &'a str) -> McpContext<'a> {
        McpContext::new(
            method,
            self.tool_name.as_deref(),
            &self.arguments,
            &self.tools,
            &self.history,
        )
    }

    fn into_evaluation_context(
        self,
        audit: &RequestAudit<'_>,
        llm_result: String,
    ) -> crate::host::types::EvaluationContext {
        crate::host::types::EvaluationContext {
            method: audit.method.to_owned(),
            namespace: audit.namespace.to_owned(),
            tool_name: self.tool_name,
            arguments: self.arguments.into_iter().collect(),
            llm_result,
            conversation_id: self.conversation_id,
        }
    }
}

/// One run of the selected evaluator: its engine, then its action processor.
struct ProcessorRun<'a> {
    ctx: &'a HttpFilterContext<'a>,
    selected: &'a SelectedEvaluator,
    inputs: ExecutionInputs,
    schema: Option<std::sync::Arc<crate::schema::CompiledSchema>>,
}

impl ProcessorRun<'_> {
    /// Runs the evaluation engine (for example an LLM) of the selected evaluator. A failure
    /// is counted for the evaluator and becomes the outcome.
    async fn run_engine(
        &self,
        audit: &RequestAudit<'_>,
        request: &RequestInputs,
        trace: Option<&Span>,
    ) -> Result<String, crate::evaluation::EvaluationError> {
        let selected = self.selected;
        let mcp = request.mcp_context(audit.method);
        Span::instrument(
            trace,
            crate::evaluation::execute_with_snapshot(
                &selected.evaluator,
                &selected.evaluator.engine,
                &selected.config,
                &crate::evaluation::EvaluationContext {
                    state: &selected.state,
                    mcp: &mcp,
                    namespace: audit.namespace,
                    arguments: &request.raw_arguments,
                    schema_retry: Some(&audit.schema_retry),
                    compiled_schema: self.schema.as_deref(),
                    metrics: self.ctx.extensions.get::<MetricsStore>(),
                    trace,
                },
            ),
        )
        .await
        .inspect_err(|_| selected.config.record_failure(&selected.evaluator.name))
    }

    async fn run(
        self,
        audit: &RequestAudit<'_>,
        eval_ctx: crate::host::types::EvaluationContext,
        evaluation: Option<Span>,
    ) -> Outcome {
        let SelectedEvaluator {
            state,
            config,
            evaluator,
        } = self.selected;
        let metrics = self.ctx.extensions.get::<MetricsStore>();
        let (compiled, execution) = self.into_execution(audit);
        let wasm_start = std::time::Instant::now();
        let result = state
            .processor_runner()
            .run_traced(compiled, execution, eval_ctx, evaluation)
            .await;
        if let Some(metrics) = metrics {
            record_processor_run(metrics, &evaluator.name, wasm_start.elapsed(), &result);
        }
        match result {
            Ok(result) => {
                config.record_success(&evaluator.name);
                Outcome::Evaluated {
                    action: result.action,
                    side_effects_suppressed: result.side_effects_suppressed,
                }
            }
            Err(failure) => {
                config.record_failure(&evaluator.name);
                Outcome::Failure(failure)
            }
        }
    }

    /// The compiled processor and its production execution context.
    fn into_execution(
        self,
        audit: &RequestAudit<'_>,
    ) -> (
        std::sync::Arc<crate::engine::CompiledEvaluator>,
        crate::engine::ExecutionContext,
    ) {
        let copy_grant = self
            .ctx
            .extensions
            .get::<ToolCopyGrant>()
            .filter(|grant| grant.evaluator == self.selected.evaluator.name)
            .cloned();
        let execution = crate::engine::ExecutionContext {
            scope: audit.scope.clone(),
            copy_grant,
            registry: self.inputs.registry,
            interactions: self.inputs.interactions,
            compiled_schema: self.schema,
            mode: crate::engine::ExecutionMode::Production,
            limits: None,
            allow_side_effects: audit.posture.mode == EnforcementMode::Enforce,
        };
        (self.inputs.compiled, execution)
    }
}

fn record_processor_run(
    metrics: &MetricsStore,
    evaluator: &str,
    duration: std::time::Duration,
    result: &Result<crate::engine::EvaluationResult, EvaluatorFailure>,
) {
    metrics.record_wasm_execution(evaluator, duration);
    // An overloaded runner rejects the run before the module starts.
    if matches!(result, Err(EvaluatorFailure::Processor(_))) {
        metrics.record_wasm_failure(evaluator);
    }
}

fn is_governed_method(method: &str) -> bool {
    matches!(
        method,
        wanaku_types::TOOLS_CALL | wanaku_types::RESOURCES_READ | wanaku_types::PROMPTS_GET
    )
}

const fn skip_external(posture: &GovernancePosture, engine: &EvaluationEngine) -> bool {
    matches!(posture.mode, EnforcementMode::Audit)
        && matches!(posture.audit_level, AuditLevel::Basic)
        && engine.is_external()
}

struct RequestAudit<'a> {
    scope: &'a AuthorizedScope,
    method: &'a str,
    namespace: &'a str,
    posture: &'a GovernancePosture,
    evaluator: Option<&'a str>,
    engine: Option<&'a EvaluationEngine>,
    revision: Option<u64>,
    start: std::time::Instant,
    schema_retry: std::sync::atomic::AtomicBool,
}

impl<'a> RequestAudit<'a> {
    fn new(
        scope: &'a AuthorizedScope,
        method: &'a str,
        namespace: &'a str,
        posture: &'a GovernancePosture,
    ) -> Self {
        Self {
            scope,
            method,
            namespace,
            posture,
            evaluator: None,
            engine: None,
            revision: None,
            start: std::time::Instant::now(),
            schema_retry: Default::default(),
        }
    }
}

fn finish(
    ctx: &mut HttpFilterContext<'_>,
    body: &mut Option<Bytes>,
    audit: &RequestAudit<'_>,
    outcome: Outcome,
) -> Result<FilterAction, FilterError> {
    record_outcome(ctx, body.as_ref(), audit, &outcome);
    if audit.posture.mode != EnforcementMode::Enforce {
        return Ok(FilterAction::Continue);
    }
    match outcome {
        Outcome::Evaluated { action, .. } => dispatch_action(
            ctx,
            audit.scope,
            action,
            audit.method,
            audit.evaluator.unwrap_or("evaluator"),
        ),
        Outcome::NoMatch | Outcome::Failure(_) | Outcome::Unavailable(_)
            if outcome.effective_allowance(audit.posture) == Allowance::Deny =>
        {
            let mut id = wanaku_filters::response::json_rpc_id_from_metadata(
                ctx.get_metadata(wanaku_filters::MCP_ID_KEY),
            );
            if id.is_null() {
                id = wanaku_filters::response::extract_json_rpc_id(body);
            }
            Ok(wanaku_filters::response::json_rpc_error(
                &id,
                -32001,
                &format!("evaluator: {}", outcome.reason()),
            ))
        }
        _ => Ok(FilterAction::Continue),
    }
}

fn record_outcome(
    ctx: &HttpFilterContext<'_>,
    body: Option<&Bytes>,
    audit: &RequestAudit<'_>,
    outcome: &Outcome,
) {
    let effective = outcome.effective_action(audit.posture);
    if let Some(metrics) = ctx.extensions.get::<MetricsStore>() {
        metrics.record_governance(
            audit.posture.mode,
            governance_outcome(audit.posture, outcome),
        );
        if let Some(name) = audit.evaluator {
            metrics.record_evaluator_decision(name, effective);
            metrics.record_pipeline_duration(name, audit.start.elapsed());
        }
    }
    if let Some(store) = ctx.extensions.get::<AuditHandle>() {
        store.record(outcome_event(ctx, body, audit, outcome));
    }
}

fn governance_outcome(posture: &GovernancePosture, outcome: &Outcome) -> GovernanceOutcome {
    if posture.mode == EnforcementMode::Disabled {
        return GovernanceOutcome::Disabled;
    }
    let deny = outcome.proposed_allowance(posture) == Allowance::Deny;
    match outcome {
        Outcome::Skipped(_) => GovernanceOutcome::AuditSkipped,
        Outcome::NoMatch => {
            if deny {
                GovernanceOutcome::NoMatchDeny
            } else {
                GovernanceOutcome::NoMatchAllow
            }
        }
        Outcome::Failure(_) | Outcome::Unavailable(_) => {
            if deny {
                GovernanceOutcome::FailClosed
            } else {
                GovernanceOutcome::FailOpen
            }
        }
        Outcome::Evaluated { .. } => match (posture.mode, deny) {
            (EnforcementMode::Audit, true) => GovernanceOutcome::AuditDeny,
            (EnforcementMode::Audit, false) => GovernanceOutcome::AuditAllow,
            (_, true) => GovernanceOutcome::EnforcedDeny,
            (_, false) => GovernanceOutcome::EnforcedAllow,
        },
    }
}

fn outcome_event(
    ctx: &HttpFilterContext<'_>,
    body: Option<&Bytes>,
    audit: &RequestAudit<'_>,
    outcome: &Outcome,
) -> AuditEvent {
    let mut event = AuditEvent::new(
        AuditCategory::Decision,
        audit_decision(outcome.effective_action(audit.posture)),
        audit.method,
        format!("evaluator_{}", outcome.reason()),
        "Evaluator governance decision.",
    );
    event.namespace = Some(audit.namespace.to_owned());
    add_scope_attributes(&mut event, ctx);
    event.evaluator = audit.evaluator.map(str::to_owned);
    event.filter = Some("wanaku_evaluator".to_owned());
    event.policy_revision = audit.revision.map(|revision| revision.to_string());
    event.target = wanaku_filters::audit_target(ctx, audit.method).map(str::to_owned);
    event.target_type = target_type(audit.method).map(str::to_owned);
    event.duration_ms = u64::try_from(audit.start.elapsed().as_millis()).ok();
    add_outcome_attributes(&mut event, audit, outcome);
    wanaku_types::audit::add_mcp_request_context_with_id(
        &mut event,
        body.map(bytes::Bytes::as_ref),
        ctx.request_id(),
    );
    if let Some(execution) = ctx.extensions.get::<wanaku_types::audit::McpExecutionId>() {
        execution.attach(&mut event, ctx.request_id());
    }
    event
}

fn audit_decision(effective_action: &str) -> AuditDecision {
    match effective_action {
        "block" => AuditDecision::Block,
        "reject_malformed" => AuditDecision::RejectMalformed,
        "warn" => AuditDecision::Warn,
        _ => AuditDecision::Allow,
    }
}

/// Adds the handler ancestry and the virtual namespace scope to an audit event.
fn add_scope_attributes(event: &mut AuditEvent, ctx: &HttpFilterContext<'_>) {
    if let Some(invocation) = ctx
        .extensions
        .get::<wanaku_types::wasm::InvocationContext>()
        .filter(|context| !context.ancestry().is_empty())
    {
        event.attributes.insert(
            "handler_ancestry".to_owned(),
            serde_json::json!(invocation.ancestry()),
        );
    }
    if let Some(virtual_namespace) = ctx.get_metadata(VIRTUAL_NAMESPACE_METADATA_KEY) {
        event.attributes.insert(
            "virtual_namespace".to_owned(),
            serde_json::json!(virtual_namespace),
        );
        event.attributes.insert(
            "concrete_namespace".to_owned(),
            serde_json::json!(ctx.get_metadata(wanaku_types::NAMESPACE_METADATA_KEY)),
        );
    }
}

fn target_type(method: &str) -> Option<&'static str> {
    match method {
        wanaku_types::TOOLS_CALL => Some("tool"),
        wanaku_types::RESOURCES_READ => Some("resource"),
        wanaku_types::PROMPTS_GET => Some("prompt"),
        _ => None,
    }
}

fn suppressed_effects(outcome: &Outcome, posture: &GovernancePosture) -> Option<bool> {
    match outcome {
        Outcome::Failure(
            EvaluatorFailure::Processor(_) | EvaluatorFailure::ProcessorOverloaded,
        ) if posture.mode == EnforcementMode::Audit => None,
        Outcome::Evaluated {
            action,
            side_effects_suppressed,
        } => Some(
            *side_effects_suppressed
                || (posture.mode == EnforcementMode::Audit
                    && !matches!(action, ActionResult::Pass)),
        ),
        _ => Some(false),
    }
}

fn processor_outcome(outcome: &Outcome, posture: &GovernancePosture) -> Option<&'static str> {
    match outcome {
        Outcome::Evaluated { .. } => outcome.proposed_action(posture),
        Outcome::Failure(
            EvaluatorFailure::Processor(_) | EvaluatorFailure::ProcessorOverloaded,
        ) => Some("error"),
        _ => None,
    }
}

const fn evaluation_status(outcome: &Outcome) -> &'static str {
    match outcome {
        Outcome::Skipped(_) => "not_evaluated",
        Outcome::Failure(_) | Outcome::Unavailable(_) => "error",
        Outcome::NoMatch => "no_match",
        Outcome::Evaluated { .. } => "evaluated",
    }
}

fn add_engine_attributes(event: &mut AuditEvent, engine: &EvaluationEngine) {
    event
        .attributes
        .insert("engine".to_owned(), serde_json::json!(engine.kind()));
    if let EvaluationEngine::Opa(opa) = engine {
        event.attributes.insert(
            "decision_path".to_owned(),
            serde_json::json!(opa.decision_path),
        );
    }
}

fn add_outcome_attributes(event: &mut AuditEvent, audit: &RequestAudit<'_>, outcome: &Outcome) {
    if let serde_json::Value::Object(attributes) = serde_json::json!({
        "effective_action": outcome.effective_action(audit.posture),
        "would_be_action": outcome.proposed_action(audit.posture),
        "enforcement_mode": audit.posture.mode,
        "audit_level": audit.posture.audit_level,
        "skipped": matches!(outcome, Outcome::Skipped(_)),
        "failure": outcome.failure_used(),
        "side_effects_suppressed": suppressed_effects(outcome, audit.posture),
        "no_match": matches!(outcome, Outcome::NoMatch),
        "evaluation_status": evaluation_status(outcome),
        "schema_retries": u8::from(audit.schema_retry.load(std::sync::atomic::Ordering::Relaxed)),
        "processor_outcome": processor_outcome(outcome, audit.posture),
    }) {
        event.attributes.extend(attributes);
    }
    if let Some(engine) = audit.engine {
        add_engine_attributes(event, engine);
    }
    if audit.posture.mode == EnforcementMode::Disabled {
        event.attributes.insert(
            "disabled_reason".to_owned(),
            serde_json::json!(audit.posture.disabled_reason),
        );
    }
}

fn dispatch_action(
    ctx: &mut HttpFilterContext<'_>,
    scope: &AuthorizedScope,
    result: ActionResult,
    method: &str,
    evaluator_name: &str,
) -> Result<FilterAction, FilterError> {
    let json_rpc_id = wanaku_filters::response::json_rpc_id_from_metadata(
        ctx.get_metadata(wanaku_filters::MCP_ID_KEY),
    );
    match result {
        ActionResult::Pass => Ok(FilterAction::Continue),
        ActionResult::FilterTools(tool_names) => {
            if method != wanaku_types::TOOLS_LIST {
                tracing::warn!(evaluator = %evaluator_name, "filter_tools called on non-tools/list, ignoring");
                return Ok(FilterAction::Continue);
            }
            Ok(filtered_tools(ctx, scope, &tool_names, &json_rpc_id))
        }
        ActionResult::SetMetadata(key, value) => {
            Ok(set_evaluator_metadata(ctx, &key, &value, &json_rpc_id))
        }
        signal => Ok(signal_action(ctx, signal, evaluator_name, &json_rpc_id)),
    }
}

/// Applies a block, a malformed-input rejection or a warning from an evaluator.
fn signal_action(
    ctx: &mut HttpFilterContext<'_>,
    signal: ActionResult,
    evaluator_name: &str,
    json_rpc_id: &serde_json::Value,
) -> FilterAction {
    match signal {
        ActionResult::Block(reason) => {
            tracing::warn!(evaluator = %evaluator_name, reason = %reason, "request blocked");
            wanaku_filters::response::json_rpc_error(
                json_rpc_id,
                -32001,
                &format!("blocked by evaluator {evaluator_name}: {reason}"),
            )
        }
        ActionResult::RejectMalformed(reason) => {
            tracing::warn!(evaluator = %evaluator_name, reason = %reason, "rejected: malformed input");
            wanaku_filters::response::json_rpc_error(
                json_rpc_id,
                -32002,
                &format!("evaluator {evaluator_name}: malformed input — {reason}"),
            )
        }
        ActionResult::Warn(message) => {
            tracing::warn!(evaluator = %evaluator_name, message = %message, "evaluator warning");
            ctx.set_metadata(
                format!("wanaku.evaluator.{evaluator_name}.warning"),
                &message,
            );
            FilterAction::Continue
        }
        ActionResult::Pass | ActionResult::FilterTools(_) | ActionResult::SetMetadata(..) => {
            FilterAction::Continue
        }
    }
}

/// Sets request metadata for an evaluator. Routing metadata cannot change.
fn set_evaluator_metadata(
    ctx: &mut HttpFilterContext<'_>,
    key: &str,
    value: &str,
    json_rpc_id: &serde_json::Value,
) -> FilterAction {
    if protected_routing_metadata(key) {
        return wanaku_filters::response::json_rpc_error(
            json_rpc_id,
            -32002,
            "evaluator cannot change routing metadata",
        );
    }
    ctx.set_metadata(key, value);
    FilterAction::Continue
}

/// Answers `tools/list` with only the named tools that the scope can see.
fn filtered_tools(
    ctx: &HttpFilterContext<'_>,
    scope: &AuthorizedScope,
    tool_names: &[String],
    json_rpc_id: &serde_json::Value,
) -> FilterAction {
    let registry = ctx.extensions.get::<RuntimeRegistry>();
    let mcp_tools: Vec<_> = tool_names
        .iter()
        .filter_map(|name| scope.tool(registry?, name))
        .map(|tool| tool.mcp_definition())
        .collect();

    let response = serde_json::json!({
        "jsonrpc": "2.0",
        "id": json_rpc_id,
        "result": { "tools": mcp_tools }
    });
    FilterAction::Reject(wanaku_filters::response::json_response(Bytes::from(
        response.to_string(),
    )))
}

/// The `params.arguments` object with its JSON types, or an empty object.
fn parse_raw_arguments(body: &Option<Bytes>) -> serde_json::Value {
    body.as_ref()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(bytes).ok())
        .and_then(|mut parsed| {
            parsed
                .pointer_mut("/params/arguments")
                .map(serde_json::Value::take)
        })
        .filter(serde_json::Value::is_object)
        .unwrap_or_else(|| serde_json::json!({}))
}

fn string_arguments(arguments: &serde_json::Value) -> HashMap<String, String> {
    arguments
        .as_object()
        .map(|args| {
            args.iter()
                .map(|(k, v)| {
                    let value_str = match v {
                        serde_json::Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    (k.clone(), value_str)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn protected_routing_metadata(key: &str) -> bool {
    matches!(
        key,
        wanaku_types::NAMESPACE_METADATA_KEY
            | VIRTUAL_NAMESPACE_METADATA_KEY
            | wanaku_filters::MCP_METHOD_KEY
            | wanaku_filters::MCP_NAME_KEY
            | wanaku_filters::MCP_ID_KEY
    ) || key.starts_with("wanaku.a2a.")
        || key.starts_with("a2a.")
}

#[cfg(test)]
#[path = "../tests/support/filter_context.rs"]
mod test_context;

#[cfg(test)]
mod tests {
    #[path = "scope_tests.rs"]
    mod scope_tests;
    use super::test_context::make_filter_context;
    use super::*;
    use crate::engine::EvaluatorExecutionError;
    use crate::evaluation::EvaluationError;
    use praxis_filter::Request;
    use wanaku_infra::audit::InMemoryAuditStore;
    use wanaku_infra::trace::TraceStore;
    use wanaku_types::governance::{FailureBehavior, NoMatchBehavior};
    use wanaku_types::registry::ToolRegistry;
    use wanaku_types::trace::{SpanStatus, Timeline, TimelineQuery, TracePage};
    static EMPTY_SCOPE: std::sync::LazyLock<AuthorizedScope> =
        std::sync::LazyLock::new(AuthorizedScope::default);
    fn test_filter() -> EvaluatorFilter {
        EvaluatorFilter {
            max_body_bytes: 1024,
        }
    }

    const fn continues(action: &FilterAction) -> bool {
        matches!(action, FilterAction::Continue)
    }

    /// Installs an in-memory audit store in the context and returns it.
    fn install_audit_store(ctx: &mut HttpFilterContext<'_>) -> InMemoryAuditStore {
        let store = InMemoryAuditStore::new(10);
        ctx.extensions
            .insert(AuditHandle::new(std::sync::Arc::new(store.clone())));
        store
    }

    fn first_event(store: &InMemoryAuditStore) -> AuditEvent {
        store
            .query(&wanaku_types::audit::AuditQuery::default())
            .events
            .into_iter()
            .next()
            .expect("audit event")
    }

    fn request() -> Request {
        Request {
            method: http::Method::POST,
            uri: "/mcp".parse().unwrap(),
            headers: http::HeaderMap::new(),
        }
    }
    fn audit(posture: &GovernancePosture) -> RequestAudit<'_> {
        RequestAudit {
            scope: &EMPTY_SCOPE,
            method: "tools/call",
            namespace: "default",
            posture,
            evaluator: Some("test"),
            engine: None,
            revision: Some(42),
            start: std::time::Instant::now(),
            schema_retry: Default::default(),
        }
    }

    async fn discovery_result(
        state: Option<&EvaluatorState>,
        method: &str,
        namespace: &str,
    ) -> FilterAction {
        let request = request();
        let mut ctx = make_filter_context(&request);
        ctx.set_metadata(wanaku_filters::MCP_METHOD_KEY, method);
        ctx.set_metadata(wanaku_types::NAMESPACE_METADATA_KEY, namespace);
        if let Some(state) = state {
            ctx.extensions.insert(state.clone());
        }
        EvaluatorFilter {
            max_body_bytes: 1024,
        }
        .handle_body(&mut ctx, &mut None)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn implicit_baseline_governs_actions_but_preserves_protocol_and_discovery() {
        let empty = EvaluatorState::new();
        let invalid = EvaluatorState::new();
        invalid.mark_invalid("configuration_invalid");
        for state in [None, Some(empty), Some(invalid)] {
            for (method, allowed) in [
                (wanaku_types::INITIALIZE, true),
                (wanaku_types::NOTIFICATIONS_INITIALIZED, true),
                (wanaku_types::PING, true),
                (wanaku_types::TOOLS_LIST, true),
                (wanaku_types::RESOURCES_LIST, true),
                (wanaku_types::RESOURCES_TEMPLATES_LIST, true),
                (wanaku_types::PROMPTS_LIST, true),
                (wanaku_types::TOOLS_CALL, false),
                (wanaku_types::RESOURCES_READ, false),
                (wanaku_types::PROMPTS_GET, false),
            ] {
                let result = Box::pin(discovery_result(state.as_ref(), method, "default")).await;
                assert_eq!(
                    matches!(result, FilterAction::Continue),
                    allowed,
                    "method: {method}"
                );
            }
        }
    }

    /// `shared` in curated and tenant-b, and `private` in tenant-b. Each description is
    /// the namespace.
    fn duplicate_name_registry() -> RuntimeRegistry {
        let registry = RuntimeRegistry::new();
        for (name, namespace) in [
            ("shared", "curated"),
            ("shared", "tenant-b"),
            ("private", "tenant-b"),
        ] {
            registry.register_tool(
                serde_json::from_value(serde_json::json!({
                    "name": name, "description": namespace, "uri": "test", "type": "mcp-forward",
                    "inputSchema": {}, "namespace": namespace
                }))
                .unwrap(),
            );
        }
        registry
    }

    fn rejection_json(action: FilterAction) -> serde_json::Value {
        let body = match action {
            FilterAction::Reject(rejection) => rejection.body,
            _ => None,
        };
        serde_json::from_slice(&body.unwrap()).unwrap()
    }

    #[test]
    fn filter_tools_resolves_duplicate_names_in_the_request_namespace() {
        let registry = duplicate_name_registry();
        let request = request();
        let mut ctx = make_filter_context(&request);
        ctx.set_metadata(wanaku_types::NAMESPACE_METADATA_KEY, "curated");
        ctx.extensions.insert(registry);
        let action = ActionResult::FilterTools(vec!["shared".into(), "private".into()]);
        let result = dispatch_action(
            &mut ctx,
            &AuthorizedScope::new(Some("curated"), None),
            action,
            wanaku_types::TOOLS_LIST,
            "assembly",
        )
        .unwrap();
        let body = rejection_json(result);
        let names: Vec<&str> = body["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert_eq!(names, ["shared"]);
        assert_eq!(body["result"]["tools"][0]["description"], "curated");
    }

    #[tokio::test]
    async fn explicit_discovery_evaluator_remains_governed_in_its_namespace() {
        let state = EvaluatorState::new();
        state.load_evaluators(vec![
            serde_json::from_value(serde_json::json!({
                "name":"discovery", "trigger":{"method":"tools/list", "namespace":"protected"},
                "engine":{"type":"passthrough"}, "processor":{"path":"missing.wasm"}
            }))
            .unwrap(),
        ]);
        for namespace in ["protected", "default"] {
            let result = Box::pin(discovery_result(
                Some(&state),
                wanaku_types::TOOLS_LIST,
                namespace,
            ))
            .await;
            assert_eq!(
                matches!(result, FilterAction::Continue),
                namespace == "default"
            );
        }
    }

    #[tokio::test]
    async fn missing_state_and_empty_configuration_follow_distinct_policies() {
        let request = request();
        let filter = EvaluatorFilter {
            max_body_bytes: 1024,
        };
        for has_state in [false, true] {
            for allow in [false, true] {
                let mut ctx = make_filter_context(&request);
                ctx.set_metadata(wanaku_filters::MCP_METHOD_KEY, "tools/call");
                let mut governance = GovernanceConfig::default();
                if has_state {
                    governance.default.no_match = if allow {
                        NoMatchBehavior::Allow
                    } else {
                        NoMatchBehavior::Deny
                    };
                    ctx.extensions.insert(EvaluatorState::new());
                } else {
                    governance.default.on_failure = if allow {
                        FailureBehavior::Allow
                    } else {
                        FailureBehavior::Deny
                    };
                }
                ctx.extensions.insert(governance);
                let result = filter.handle_body(&mut ctx, &mut None).await.unwrap();
                assert_eq!(matches!(result, FilterAction::Continue), allow);
            }
        }
    }

    #[tokio::test]
    async fn disabled_bypasses_missing_state_and_records_no_evaluation() {
        let request = request();
        let mut ctx = make_filter_context(&request);
        ctx.set_metadata(wanaku_filters::MCP_METHOD_KEY, "tools/call");
        let mut governance = GovernanceConfig::default();
        governance.default.mode = EnforcementMode::Disabled;
        governance.default.disabled_reason = Some("maintenance".into());
        ctx.extensions.insert(governance);
        let store = install_audit_store(&mut ctx);
        let result = test_filter().handle_body(&mut ctx, &mut None).await;
        assert!(continues(&result.unwrap()));
        let event = first_event(&store);
        assert_eq!(event.reason_code, "evaluator_disabled");
        assert_eq!(event.attributes["evaluation_status"], "not_evaluated");
        assert_eq!(event.attributes["disabled_reason"], "maintenance");
        assert_eq!(event.attributes["would_be_action"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn namespace_override_applies_before_state_access() {
        let request = request();
        let filter = EvaluatorFilter {
            max_body_bytes: 1024,
        };
        let governance: GovernanceConfig =
            serde_yaml::from_str("namespaces:\n  sandbox:\n    mode: audit\n").unwrap();
        for namespace in ["sandbox", "production"] {
            let mut ctx = make_filter_context(&request);
            ctx.set_metadata(wanaku_filters::MCP_METHOD_KEY, "tools/call");
            ctx.set_metadata(wanaku_types::NAMESPACE_METADATA_KEY, namespace);
            ctx.extensions.insert(governance.clone());
            let result = filter.handle_body(&mut ctx, &mut None).await.unwrap();
            assert_eq!(
                matches!(result, FilterAction::Continue),
                namespace == "sandbox"
            );
        }
    }

    /// Audit mode records the action as suppressed and leaves the body and metadata unchanged.
    fn assert_audit_suppresses(
        request: &Request,
        posture: &GovernancePosture,
        action: ActionResult,
    ) {
        let mut ctx = make_filter_context(request);
        let mut body = Some(Bytes::from_static(b"original"));
        let original_metadata = ctx.filter_metadata.clone();
        let suppressed = !matches!(action, ActionResult::Pass);
        let outcome = Outcome::Evaluated {
            action,
            side_effects_suppressed: false,
        };
        let event = outcome_event(&ctx, body.as_ref(), &audit(posture), &outcome);
        assert_eq!(event.decision, AuditDecision::Allow);
        assert_eq!(
            event.attributes["side_effects_suppressed"],
            serde_json::json!(suppressed)
        );
        assert_eq!(event.attributes["evaluation_status"], "evaluated");
        assert_eq!(event.attributes["schema_retries"], 0);
        assert_eq!(
            event.attributes["processor_outcome"],
            event.attributes["would_be_action"],
        );
        assert_eq!(event.policy_revision.as_deref(), Some("42"));
        assert!(!serde_json::to_string(&event).unwrap().contains("secret"));
        assert!(matches!(
            finish(&mut ctx, &mut body, &audit(posture), outcome).unwrap(),
            FilterAction::Continue
        ));
        assert_eq!(body, Some(Bytes::from_static(b"original")));
        assert_eq!(ctx.filter_metadata, original_metadata);
    }

    #[test]
    fn audit_suppresses_all_processor_actions_and_retains_revision() {
        let request = request();
        let posture = GovernancePosture {
            mode: EnforcementMode::Audit,
            audit_level: AuditLevel::Full,
            ..GovernancePosture::default()
        };
        for action in [
            ActionResult::Pass,
            ActionResult::Block("secret".into()),
            ActionResult::RejectMalformed("secret".into()),
            ActionResult::Warn("secret".into()),
            ActionResult::FilterTools(vec![]),
            ActionResult::SetMetadata("injected".into(), "secret".into()),
            ActionResult::SetMetadata(wanaku_types::NAMESPACE_METADATA_KEY.into(), "secret".into()),
        ] {
            assert_audit_suppresses(&request, &posture, action);
        }
    }

    /// Finishes a request with an outcome and reports whether the request continues.
    fn finish_continues(request: &Request, posture: &GovernancePosture, outcome: Outcome) -> bool {
        let mut ctx = make_filter_context(request);
        let result = finish(&mut ctx, &mut None, &audit(posture), outcome);
        continues(&result.unwrap())
    }

    #[test]
    fn operational_failures_and_invalid_configuration_obey_mode_matrix() {
        let request = request();
        for mode in [EnforcementMode::Enforce, EnforcementMode::Audit] {
            for failure in [FailureBehavior::Allow, FailureBehavior::Deny] {
                let posture = GovernancePosture {
                    mode,
                    on_failure: failure,
                    ..GovernancePosture::default()
                };
                for reason in [
                    EvaluatorFailure::StateUnavailable,
                    EvaluatorFailure::RegistryUnavailable,
                    EvaluatorFailure::InteractionsUnavailable,
                    EvaluatorFailure::Engine(EvaluationError::Remote),
                    EvaluatorFailure::Engine(EvaluationError::Schema),
                    EvaluatorFailure::ProcessorUnavailable,
                    EvaluatorFailure::Processor(EvaluatorExecutionError::Execution),
                ] {
                    assert_eq!(
                        finish_continues(&request, &posture, Outcome::Failure(reason)),
                        mode == EnforcementMode::Audit || failure == FailureBehavior::Allow
                    );
                }
                let invalid = Outcome::Unavailable("configuration_invalid");
                assert_eq!(
                    finish_continues(&request, &posture, invalid),
                    mode == EnforcementMode::Audit
                );
            }
        }
    }

    #[tokio::test]
    #[ignore = "requires actions/dist built with cargo-component"]
    async fn full_audit_calls_remote_and_processor_without_enforcing_block() {
        let wasm = example_action("safety_review_action.wasm");
        let request = request();
        for mode in [EnforcementMode::Enforce, EnforcementMode::Audit] {
            let server = single_post_server(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"choices":[{"message":{"content":"{\"level\":\"red\",\"reason\":\"dangerous\"}"}}]}))).await;
            let state = EvaluatorState::new();
            state
                .load_llm_connections(vec![llm_connection(&server.uri(), "secret")])
                .unwrap();
            state.load_evaluators(vec![serde_json::from_value(serde_json::json!({"name":"remote","trigger":{"method":"tools/call"},"engine":{"type":"llm","connection":"remote","operation":"classify","prompt":"test"},"processor":{"path":wasm}})).unwrap()]);
            let mut governance = GovernanceConfig::default();
            governance.default.mode = mode;
            governance.default.audit_level = AuditLevel::Full;
            let mut ctx = tools_call_context(&request, state, governance);
            let metadata = ctx.filter_metadata.clone();
            let original = Bytes::from_static(TOOLS_CALL_BODY);
            let mut body = Some(original.clone());
            let (result, event) = Box::pin(run_audited(&mut ctx, &mut body)).await;
            assert_eq!(continues(&result), mode == EnforcementMode::Audit);
            assert_eq!(body, Some(original));
            assert_eq!(ctx.filter_metadata, metadata);
            assert_eq!(event.reason_code, "evaluator_evaluated");
            assert_eq!(event.attributes["would_be_action"], "block");
            let effective = if mode == EnforcementMode::Audit {
                "pass"
            } else {
                "block"
            };
            assert_eq!(event.attributes["effective_action"], effective);
            server.verify().await;
        }
    }

    const TOOLS_CALL_BODY: &[u8] =
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"arguments":{}}}"#;

    /// The path of a sample action from `actions/dist`.
    fn example_action(file: &str) -> std::path::PathBuf {
        let wasm = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../../actions/dist/{file}"));
        assert!(
            wasm.is_file(),
            "missing example action {}: build the actions with cargo-component first",
            wasm.display()
        );
        wasm
    }

    fn llm_connection(url: &str, api_key: &str) -> crate::config::LlmConnection {
        crate::config::LlmConnection {
            name: "remote".into(),
            url: url.to_owned(),
            model: "test".into(),
            api_key: api_key.into(),
        }
    }

    /// A mock server that answers exactly one POST request with `response`.
    async fn single_post_server(response: wiremock::ResponseTemplate) -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(response)
            .expect(1)
            .mount(&server)
            .await;
        server
    }

    /// A `tools/call` context with the state, the governance, an empty
    /// registry, and an interaction store.
    fn tools_call_context(
        request: &Request,
        state: EvaluatorState,
        governance: GovernanceConfig,
    ) -> HttpFilterContext<'_> {
        let mut ctx = make_filter_context(request);
        ctx.set_metadata(wanaku_filters::MCP_METHOD_KEY, wanaku_types::TOOLS_CALL);
        ctx.extensions.insert(governance);
        ctx.extensions.insert(state);
        ctx.extensions.insert(RuntimeRegistry::new());
        ctx.extensions.insert(InMemoryInteractionStore::new(10));
        ctx
    }

    /// Run the filter and return its action and the first audit event.
    async fn run_audited(
        ctx: &mut HttpFilterContext<'_>,
        body: &mut Option<Bytes>,
    ) -> (FilterAction, AuditEvent) {
        let store = install_audit_store(ctx);
        let result = test_filter().handle_body(ctx, body).await.unwrap();
        (result, first_event(&store))
    }

    /// Governance that is disabled everywhere except in one enforced namespace.
    fn enforced_only_in(namespace: &str) -> GovernanceConfig {
        let mut governance = GovernanceConfig {
            default: GovernancePosture {
                mode: EnforcementMode::Disabled,
                disabled_reason: Some("test".to_owned()),
                ..GovernancePosture::default()
            },
            ..GovernanceConfig::default()
        };
        governance.namespaces.insert(
            namespace.to_owned(),
            wanaku_types::governance::GovernancePostureOverride {
                mode: Some(EnforcementMode::Enforce),
                ..Default::default()
            },
        );
        governance
    }

    #[tokio::test]
    async fn virtual_evaluator_enforces_each_scope_and_audits_both() -> Result<(), FilterError> {
        for enforced in ["kafka", "integration"] {
            let request = request();
            let mut ctx = make_filter_context(&request);
            ctx.set_metadata(wanaku_filters::MCP_METHOD_KEY, wanaku_types::TOOLS_CALL);
            ctx.set_metadata(wanaku_types::NAMESPACE_METADATA_KEY, "kafka");
            ctx.set_metadata(VIRTUAL_NAMESPACE_METADATA_KEY, "integration");
            ctx.extensions.insert(enforced_only_in(enforced));
            let store = install_audit_store(&mut ctx);
            let action = test_filter().handle_body(&mut ctx, &mut None).await?;
            assert!(matches!(action, FilterAction::Reject(_)));
            let events = store.query(&Default::default()).events;
            assert_eq!(events.len(), 2);
            for event in events {
                assert_eq!(event.attributes["virtual_namespace"], "integration");
                assert_eq!(event.attributes["concrete_namespace"], "kafka");
            }
        }
        Ok(())
    }

    #[test]
    fn evaluator_cannot_override_virtual_or_concrete_routing() -> Result<(), FilterError> {
        for key in [
            wanaku_types::NAMESPACE_METADATA_KEY,
            VIRTUAL_NAMESPACE_METADATA_KEY,
            wanaku_filters::MCP_METHOD_KEY,
            wanaku_filters::MCP_NAME_KEY,
            wanaku_filters::MCP_ID_KEY,
            "wanaku.a2a.agent",
            "a2a.task",
        ] {
            let request = request();
            let mut ctx = make_filter_context(&request);
            ctx.set_metadata(key, "original");
            let action = dispatch_action(
                &mut ctx,
                &AuthorizedScope::default(),
                ActionResult::SetMetadata(key.to_owned(), "outside".to_owned()),
                wanaku_types::TOOLS_CALL,
                "test",
            )?;
            let FilterAction::Reject(rejection) = action else {
                unreachable!("protected key was not rejected");
            };
            let body: serde_json::Value = serde_json::from_slice(&rejection.body.unwrap()).unwrap();
            let error = serde_json::json!({
                "code": -32002, "message": "evaluator cannot change routing metadata"
            });
            assert_eq!(body["error"], error);
            assert_eq!(ctx.get_metadata(key), Some("original"));
        }
        Ok(())
    }

    #[test]
    fn evaluator_sets_custom_metadata() -> Result<(), FilterError> {
        let request = request();
        let mut ctx = make_filter_context(&request);
        let action = dispatch_action(
            &mut ctx,
            &AuthorizedScope::default(),
            ActionResult::SetMetadata("wanaku.risk_level".to_owned(), "high".to_owned()),
            wanaku_types::TOOLS_CALL,
            "test",
        )?;
        assert!(matches!(action, FilterAction::Continue));
        assert_eq!(ctx.get_metadata("wanaku.risk_level"), Some("high"));
        Ok(())
    }

    #[tokio::test]
    async fn live_evaluator_traces_schema_correction_and_wasm() {
        let server = wiremock::MockServer::start().await;
        let timeline = traced_timeline(traced_llm_state(&server).await).await;
        let span = |category| {
            timeline
                .spans
                .iter()
                .find(|span| span.category == category)
                .unwrap()
        };
        let evaluator = span(SpanCategory::Evaluator);
        let retry = span(SpanCategory::SchemaRetry);
        assert_eq!(retry.parent_span_id.as_ref(), Some(&evaluator.span_id));
        assert_eq!(retry.status, SpanStatus::Ok);
        assert_eq!(
            span(SpanCategory::WasmAction).parent_span_id.as_ref(),
            Some(&evaluator.span_id)
        );
        for category in [SpanCategory::EvaluatorLlm, SpanCategory::SchemaValidation] {
            assert_one_of_two_under_retry(&timeline, category, &retry.span_id);
        }
        assert_eq!(
            span(SpanCategory::SchemaValidation).status,
            SpanStatus::Error
        );
        server.verify().await;
    }

    /// Two spans of `category` exist, and one of them succeeded under the retry span.
    fn assert_one_of_two_under_retry(
        timeline: &Timeline,
        category: SpanCategory,
        retry_span_id: &String,
    ) {
        let spans: Vec<_> = timeline
            .spans
            .iter()
            .filter(|span| span.category == category)
            .collect();
        assert_eq!(spans.len(), 2);
        assert!(spans.iter().any(|span| {
            span.parent_span_id.as_ref() == Some(retry_span_id) && span.status == SpanStatus::Ok
        }));
    }

    /// Runs the evaluator filter for one traced `tools/call` request and returns its timeline.
    async fn traced_timeline(state: EvaluatorState) -> Timeline {
        const SESSION: &str = "evaluation-session";
        let request = request();
        let store = TraceStore::new(32);
        let mut ctx = make_filter_context(&request);
        ctx.set_metadata(wanaku_filters::MCP_METHOD_KEY, wanaku_types::TOOLS_CALL);
        ctx.extensions.insert(state);
        ctx.extensions.insert(RuntimeRegistry::new());
        ctx.extensions.insert(InMemoryInteractionStore::new(10));
        ctx.extensions.insert(store.clone());
        RequestTrace::start(&mut ctx, SpanCategory::McpRequest, None, Some(SESSION));
        let action = Box::pin(
            EvaluatorFilter {
                max_body_bytes: 1024,
            }
            .handle_body(&mut ctx, &mut None),
        )
        .await
        .unwrap();
        assert!(matches!(action, FilterAction::Continue));
        drop(ctx);
        let page = TracePage {
            offset: 0,
            limit: 100,
        };
        store
            .timeline(TimelineQuery::Conversation(SESSION), page)
            .unwrap()
    }

    /// Mounts two LLM replies: one that fails the result schema, then a valid one.
    async fn mount_llm_replies(server: &wiremock::MockServer) {
        for content in ["{}", r#"{"allowed":true}"#] {
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"choices":[{"message":{"content":content}}]}),
                ))
                .up_to_n_times(1)
                .expect(1)
                .mount(server)
                .await;
        }
    }

    async fn traced_llm_state(server: &wiremock::MockServer) -> EvaluatorState {
        mount_llm_replies(server).await;
        let state = EvaluatorState::new();
        state
            .load_llm_connections(vec![crate::config::LlmConnection {
                name: "remote".into(),
                url: server.uri(),
                model: "test".into(),
                api_key: String::new(),
            }])
            .unwrap();
        let processor =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pass.wat");
        state.load_evaluators(vec![
            serde_json::from_value(serde_json::json!({
                "name":"trace-test",
                "trigger":{"method":"tools/call"},
                "engine":{"type":"llm","connection":"remote","operation":"classify","prompt":"test",
                          "result_schema":{"type":"object","required":["allowed"]}},
                "processor":{"path":processor}
            }))
            .unwrap(),
        ]);
        state
    }

    fn looping_evaluator() -> EvaluatorState {
        fixture_evaluator("fuel-exhaustion")
    }

    fn fixture_evaluator(fixture: &str) -> EvaluatorState {
        let state = EvaluatorState::new();
        let processor = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("tests/fixtures/{fixture}.wat"));
        state.load_evaluators(vec![
            serde_json::from_value(serde_json::json!({
                "name":"loop", "trigger":{"method":"tools/call"},
                "engine":{"type":"passthrough"}, "processor":{"path":processor}
            }))
            .unwrap(),
        ]);
        state
    }

    async fn fuel_failure_result(
        state: &EvaluatorState,
        posture: GovernancePosture,
    ) -> (FilterAction, AuditEvent) {
        Box::pin(processor_result(
            state,
            posture,
            &RuntimeRegistry::new(),
            None,
        ))
        .await
    }

    async fn processor_result(
        state: &EvaluatorState,
        posture: GovernancePosture,
        registry: &RuntimeRegistry,
        grant_evaluator: Option<&str>,
    ) -> (FilterAction, AuditEvent) {
        let request = request();
        let mut ctx = make_filter_context(&request);
        ctx.set_metadata(wanaku_filters::MCP_METHOD_KEY, wanaku_types::TOOLS_CALL);
        ctx.extensions.insert(state.clone());
        ctx.extensions.insert(registry.clone());
        ctx.set_metadata(wanaku_types::NAMESPACE_METADATA_KEY, "default");
        authorize_test_principal(&mut ctx).await;
        if let Some(evaluator) = grant_evaluator {
            ctx.extensions.insert(ToolCopyGrant {
                evaluator: evaluator.to_owned(),
                source_namespace: "default".to_owned(),
                tool_name: "tool".to_owned(),
                target_namespace: "prod".to_owned(),
            });
        }
        ctx.extensions.insert(InMemoryInteractionStore::new(10));
        ctx.extensions.insert(GovernanceConfig {
            default: posture,
            ..GovernanceConfig::default()
        });
        let store = install_audit_store(&mut ctx);
        let result = test_filter()
            .handle_body(&mut ctx, &mut None)
            .await
            .unwrap();
        (result, first_event(&store))
    }

    async fn authorize_test_principal(ctx: &mut HttpFilterContext<'_>) {
        let authorization = wanaku_types::authorization::ExternalAuthorization::new(
            "alice",
            ["default".to_owned()],
        )
        .unwrap();
        ctx.extensions.insert(authorization);
        let filter =
            wanaku_filters::NamespaceAuthorizationFilter::from_config(&serde_yaml::Value::Null)
                .unwrap();
        assert!(matches!(
            filter.on_request_body(ctx, &mut None, true).await.unwrap(),
            FilterAction::Continue
        ));
    }

    /// Write a processor component that calls one single-string response function.
    fn response_processor(
        directory: &std::path::Path,
        function: &str,
        parameter: &str,
    ) -> std::path::PathBuf {
        let source = include_str!("../tests/fixtures/response.wat")
            .replace("FUNCTION", function)
            .replace("PARAMETER", parameter);
        let path = directory.join(format!("{function}.wat"));
        std::fs::write(&path, source).unwrap();
        path
    }

    /// Processor and trigger for each executable fixture case shared with simulation.
    fn executable_case(
        name: &str,
        directory: &std::path::Path,
    ) -> Option<(&'static str, std::path::PathBuf)> {
        let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        Some(match name {
            "pass" => ("tools/call", fixtures.join("pass.wat")),
            "no_match" => ("prompts/get", fixtures.join("pass.wat")),
            "suppressed_pass" => ("tools/call", fixtures.join("side-effects.wat")),
            "processor_failure" => ("tools/call", fixtures.join("fuel-exhaustion.wat")),
            "block" => (
                "tools/call",
                response_processor(directory, "block", "reason"),
            ),
            "warn" => (
                "tools/call",
                response_processor(directory, "warn", "message"),
            ),
            "malformed" => (
                "tools/call",
                response_processor(directory, "reject-malformed", "reason"),
            ),
            _ => return None,
        })
    }

    async fn live_allowed(
        definition: &crate::config::EvaluatorDef,
        posture: &GovernancePosture,
    ) -> bool {
        let state = EvaluatorState::new();
        state.load_evaluators(vec![definition.clone()]);
        let request = request();
        let mut ctx = make_filter_context(&request);
        ctx.set_metadata(wanaku_filters::MCP_METHOD_KEY, wanaku_types::TOOLS_CALL);
        ctx.set_metadata(wanaku_filters::MCP_NAME_KEY, "tool");
        ctx.extensions.insert(state);
        ctx.extensions.insert(RuntimeRegistry::new());
        ctx.extensions.insert(InMemoryInteractionStore::new(10));
        ctx.extensions.insert(GovernanceConfig {
            default: posture.clone(),
            ..GovernanceConfig::default()
        });
        let result = EvaluatorFilter {
            max_body_bytes: 1024,
        }
        .handle_body(&mut ctx, &mut None)
        .await
        .unwrap();
        matches!(result, FilterAction::Continue)
    }

    #[tokio::test]
    async fn live_and_simulation_agree_on_shared_fixture_allowance() {
        use crate::outcome::fixtures::{cases, postures};
        let directory = tempfile::tempdir().unwrap();
        let mut executed = 0;
        for case in cases() {
            let Some((trigger, processor)) = executable_case(case.name, directory.path()) else {
                continue;
            };
            let definition: crate::config::EvaluatorDef =
                serde_json::from_value(serde_json::json!({
                    "name": "shared", "trigger": {"method": trigger},
                    "engine": {"type": "passthrough"}, "processor": {"path": processor}
                }))
                .unwrap();
            let simulated = simulate(&definition);
            assert_eq!(
                simulated.side_effects_suppressed(),
                case.outcome.side_effects_suppressed(),
                "{}",
                case.name
            );
            for posture in postures() {
                Box::pin(assert_live_agrees(&case, &simulated, &definition, &posture)).await;
            }
            executed += 1;
        }
        assert_eq!(executed, 7);
    }

    /// Simulate one `tools/call` with external engines suppressed.
    fn simulate(definition: &crate::config::EvaluatorDef) -> Outcome {
        let prepared =
            crate::simulation::prepare(&EvaluatorState::new(), vec![definition.clone()]).unwrap();
        let arguments = HashMap::new();
        prepared
            .evaluate(
                &crate::simulation::SimulationInput {
                    method: wanaku_types::TOOLS_CALL,
                    namespace: "default",
                    target: Some("tool"),
                    arguments: &arguments,
                },
                &RuntimeRegistry::new(),
            )
            .outcome
    }

    /// The simulated and the live allowance match the fixture for one posture.
    async fn assert_live_agrees(
        case: &crate::outcome::fixtures::Case,
        simulated: &Outcome,
        definition: &crate::config::EvaluatorDef,
        posture: &GovernancePosture,
    ) {
        let context = format!("{} {posture:?}", case.name);
        let expected = case.outcome.effective_allowance(posture);
        assert_eq!(
            simulated.proposed_allowance(posture),
            (case.proposed)(posture),
            "{context}"
        );
        assert_eq!(
            simulated.effective_allowance(posture),
            expected,
            "{context}"
        );
        assert_eq!(
            Box::pin(live_allowed(definition, posture)).await,
            expected == Allowance::Allow,
            "{context}"
        );
    }

    #[tokio::test]
    async fn fuel_exhaustion_applies_failure_policy_without_blocking_audit() {
        let state = looping_evaluator();
        for (mode, failure, allowed) in [
            (EnforcementMode::Enforce, FailureBehavior::Deny, false),
            (EnforcementMode::Enforce, FailureBehavior::Allow, true),
            (EnforcementMode::Audit, FailureBehavior::Deny, true),
        ] {
            let posture = GovernancePosture {
                mode,
                on_failure: failure,
                ..GovernancePosture::default()
            };
            let (result, event) = Box::pin(fuel_failure_result(&state, posture)).await;
            assert_eq!(matches!(result, FilterAction::Continue), allowed);
            assert_eq!(event.reason_code, "evaluator_processor_execution_failed");
            assert_eq!(event.attributes["evaluation_status"], "error");
            assert_eq!(event.attributes["processor_outcome"], "error");
            assert_eq!(event.attributes["schema_retries"], 0);
            assert_eq!(
                event.attributes["effective_action"],
                if allowed { "pass" } else { "block" }
            );
        }
    }

    async fn wasm_metrics(state: &EvaluatorState) -> wanaku_infra::metrics::WasmSnapshot {
        let request = request();
        let mut ctx = make_filter_context(&request);
        ctx.set_metadata(wanaku_filters::MCP_METHOD_KEY, wanaku_types::TOOLS_CALL);
        ctx.extensions.insert(state.clone());
        ctx.extensions.insert(RuntimeRegistry::new());
        ctx.extensions.insert(InMemoryInteractionStore::new(10));
        let metrics = MetricsStore::new();
        ctx.extensions.insert(metrics.clone());
        Box::pin(test_filter().handle_body(&mut ctx, &mut None))
            .await
            .unwrap();
        metrics.snapshot().evaluators.remove("loop").unwrap().wasm
    }

    #[tokio::test]
    async fn wasm_metrics_separate_failed_missing_and_overloaded_processors() {
        let overloaded = fixture_evaluator("pass").with_processor_runner(
            crate::runner::ProcessorRunner::new(0, crate::engine::ProcessorLimits::default()),
        );
        for (name, state, executions, failures, not_found) in [
            ("pass", fixture_evaluator("pass"), 1, 0, 0),
            ("failed", looping_evaluator(), 1, 1, 0),
            ("missing", fixture_evaluator("does-not-exist"), 0, 0, 1),
            ("overloaded", overloaded, 1, 0, 0),
        ] {
            let wasm = Box::pin(wasm_metrics(&state)).await;
            assert_eq!(wasm.executions, executions, "{name}");
            assert_eq!(wasm.failures, failures, "{name}");
            assert_eq!(wasm.not_found, not_found, "{name}");
        }
    }

    #[tokio::test]
    async fn overloaded_runner_applies_failure_policy_without_blocking_audit() {
        let state = fixture_evaluator("pass").with_processor_runner(
            crate::runner::ProcessorRunner::new(0, crate::engine::ProcessorLimits::default()),
        );
        for (mode, failure, allowed) in [
            (EnforcementMode::Enforce, FailureBehavior::Deny, false),
            (EnforcementMode::Enforce, FailureBehavior::Allow, true),
            (EnforcementMode::Audit, FailureBehavior::Deny, true),
        ] {
            let posture = GovernancePosture {
                mode,
                on_failure: failure,
                ..GovernancePosture::default()
            };
            let (result, event) = Box::pin(fuel_failure_result(&state, posture)).await;
            assert_eq!(matches!(result, FilterAction::Continue), allowed);
            assert_eq!(event.reason_code, "evaluator_processor_overloaded");
            assert_eq!(
                event.attributes["effective_action"],
                if allowed { "pass" } else { "block" }
            );
        }
    }

    #[tokio::test]
    async fn runner_applies_processor_writes_only_with_an_enforced_grant() {
        let state = fixture_evaluator("side-effects");
        for (mode, grant_evaluator, copied) in [
            (EnforcementMode::Audit, Some("loop"), false),
            (EnforcementMode::Enforce, None, false),
            (EnforcementMode::Enforce, Some("different-evaluator"), false),
            (EnforcementMode::Enforce, Some("loop"), true),
        ] {
            let registry = default_tool_registry();
            let posture = GovernancePosture {
                mode,
                audit_level: AuditLevel::Full,
                ..GovernancePosture::default()
            };
            let (result, event) = Box::pin(processor_result(
                &state,
                posture,
                &registry,
                grant_evaluator,
            ))
            .await;
            assert!(matches!(result, FilterAction::Continue));
            assert_eq!(event.reason_code, "evaluator_evaluated");
            assert!(registry.get_tool("default", "tool").is_some());
            assert_eq!(registry.get_tool("prod", "tool").is_some(), copied);
        }
    }

    fn default_tool_registry() -> RuntimeRegistry {
        let registry = RuntimeRegistry::new();
        registry.register_tool(
            serde_json::from_value(serde_json::json!({
                "name": "tool", "description": "test", "uri": "test://tool",
                "type": "mcp-forward", "input_schema": {}, "namespace": "default"
            }))
            .unwrap(),
        );
        registry
    }

    #[tokio::test]
    async fn basic_audit_skips_both_remote_engines_before_dependencies() {
        let server = wiremock::MockServer::start().await;
        let request = request();
        for engine in [
            serde_json::json!({"type":"llm","connection":"remote","operation":"classify","prompt":"test"}),
            serde_json::json!({"type":"typesafe-system-one","connection":"remote","noul":{"id":"test","instructions":"test"}}),
            serde_json::json!({"type":"opa","connection":"remote","decision_path":"wanaku/allow"}),
        ] {
            let mut ctx = make_filter_context(&request);
            ctx.set_metadata(wanaku_filters::MCP_METHOD_KEY, "tools/call");
            let mut governance = GovernanceConfig::default();
            governance.default.mode = EnforcementMode::Audit;
            ctx.extensions.insert(governance);
            ctx.extensions
                .insert(remote_engine_state(&server.uri(), &engine));
            let store = install_audit_store(&mut ctx);
            let result = test_filter().handle_body(&mut ctx, &mut None).await;
            assert!(continues(&result.unwrap()));
            let event = first_event(&store);
            assert_eq!(event.reason_code, "evaluator_external_evaluation_disabled");
            assert_eq!(event.attributes["would_be_action"], serde_json::Value::Null);
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    fn remote_engine_state(url: &str, engine: &serde_json::Value) -> EvaluatorState {
        let state = EvaluatorState::new();
        state
            .load_llm_connections(vec![llm_connection(url, "secret")])
            .unwrap();
        state
            .load_system_one_connections(vec![crate::config::SystemOneConnection {
                name: "remote".into(),
                url: url.to_owned(),
                model: "test".into(),
                api_key: "secret".into(),
            }])
            .unwrap();
        state.load_opa_connections(&[opa_connection(url)]).unwrap();
        state.load_evaluators(vec![serde_json::from_value(serde_json::json!({"name":"remote","trigger":{"method":"tools/call"},"engine":engine,"processor":{"path":"missing.wasm"}})).unwrap()]);
        state
    }

    /// Every engine type with its expected external execution capability.
    const ENGINE_CASES: [(&str, bool); 5] = [
        (
            r#"{"type":"llm","connection":"remote","operation":"classify","prompt":"t"}"#,
            true,
        ),
        (
            r#"{"type":"typesafe-system-one","connection":"remote","noul":{"id":"t","instructions":"t"}}"#,
            true,
        ),
        (
            r#"{"type":"opa","connection":"remote","decision_path":"wanaku/allow"}"#,
            true,
        ),
        (r#"{"type":"passthrough"}"#, false),
        (
            r#"{"type":"patronus","model":"wolf-defender","model_dir":"models/wolf"}"#,
            false,
        ),
    ];

    /// Run one `tools/call` request without a registry extension. An executed
    /// engine stops with `registry_unavailable` before any engine or processor call.
    async fn posture_reason(
        engine: &serde_json::Value,
        mode: EnforcementMode,
        audit_level: AuditLevel,
    ) -> String {
        let request = request();
        let mut ctx = make_filter_context(&request);
        ctx.set_metadata(wanaku_filters::MCP_METHOD_KEY, "tools/call");
        let mut governance = GovernanceConfig::default();
        governance.default.mode = mode;
        governance.default.audit_level = audit_level;
        ctx.extensions.insert(governance);
        ctx.extensions
            .insert(remote_engine_state("http://127.0.0.1:1", engine));
        let store = InMemoryAuditStore::new(10);
        ctx.extensions
            .insert(AuditHandle::new(std::sync::Arc::new(store.clone())));
        let action = EvaluatorFilter {
            max_body_bytes: 1024,
        }
        .handle_body(&mut ctx, &mut None)
        .await
        .unwrap();
        assert_eq!(
            matches!(action, FilterAction::Continue),
            mode != EnforcementMode::Enforce
        );
        let events = store.query(&wanaku_types::audit::AuditQuery::default());
        events.events[0].reason_code.clone()
    }

    #[tokio::test]
    async fn engine_capabilities_select_execution_for_every_posture() {
        let postures = [
            (EnforcementMode::Enforce, AuditLevel::Basic),
            (EnforcementMode::Audit, AuditLevel::Basic),
            (EnforcementMode::Audit, AuditLevel::Full),
            (EnforcementMode::Disabled, AuditLevel::Basic),
        ];
        for (engine, external) in ENGINE_CASES {
            let engine: serde_json::Value = serde_json::from_str(engine).unwrap();
            for (mode, audit_level) in postures {
                let expected = match (mode, audit_level) {
                    (EnforcementMode::Disabled, _) => "evaluator_disabled",
                    (EnforcementMode::Audit, AuditLevel::Basic) if external => {
                        "evaluator_external_evaluation_disabled"
                    }
                    (EnforcementMode::Enforce | EnforcementMode::Audit, _) => {
                        "evaluator_registry_unavailable"
                    }
                };
                assert_eq!(
                    Box::pin(posture_reason(&engine, mode, audit_level)).await,
                    expected,
                    "engine {engine} with {mode:?}/{audit_level:?}"
                );
            }
        }
    }

    async fn patronus_result(
        state: &EvaluatorState,
        posture: GovernancePosture,
    ) -> (FilterAction, AuditEvent) {
        let request = request();
        let mut ctx = make_filter_context(&request);
        ctx.set_metadata(wanaku_filters::MCP_METHOD_KEY, wanaku_types::TOOLS_CALL);
        ctx.set_metadata(wanaku_types::NAMESPACE_METADATA_KEY, "finance");
        ctx.extensions.insert(GovernanceConfig {
            default: posture,
            ..GovernanceConfig::default()
        });
        ctx.extensions.insert(state.clone());
        ctx.extensions.insert(RuntimeRegistry::new());
        ctx.extensions.insert(InMemoryInteractionStore::new(10));
        let store = InMemoryAuditStore::new(10);
        ctx.extensions
            .insert(AuditHandle::new(std::sync::Arc::new(store.clone())));
        let action = EvaluatorFilter {
            max_body_bytes: 1024,
        }
        .handle_body(&mut ctx, &mut None)
        .await
        .unwrap();
        let event = store
            .query(&wanaku_types::audit::AuditQuery::default())
            .events
            .remove(0);
        (action, event)
    }

    #[tokio::test]
    async fn patronus_inference_failure_follows_governance() {
        let state = EvaluatorState::new();
        let wasm = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pass.wat");
        // The test helper seeds the definition without a runtime, simulating an
        // engine that cannot supply a decision. The processor would pass if run.
        state.load_evaluators(vec![crate::config::EvaluatorDef {
            name: "patronus".to_owned(),
            trigger: crate::config::TriggerDef {
                method: wanaku_types::TOOLS_CALL.to_owned(),
                namespace: Some("finance".to_owned()),
            },
            engine: EvaluationEngine::Patronus(crate::config::PatronusDef {
                model: crate::config::PatronusModel::WolfDefender,
                model_dir: "missing".into(),
                threshold: 0.5,
            }),
            processor: crate::config::ProcessorRef { path: wasm },
        }]);
        for failure in [FailureBehavior::Deny, FailureBehavior::Allow] {
            let posture = GovernancePosture {
                on_failure: failure,
                ..GovernancePosture::default()
            };
            let (action, event) = Box::pin(patronus_result(&state, posture)).await;
            assert_eq!(
                matches!(action, FilterAction::Continue),
                failure == FailureBehavior::Allow
            );
            assert_eq!(event.reason_code, "evaluator_patronus_inference_failed");
            assert!(event.attributes["processor_outcome"].is_null());
        }
    }

    fn opa_connection(url: &str) -> crate::config::OpaConnection {
        crate::config::OpaConnection {
            name: "remote".into(),
            url: url.to_owned(),
            token: Some("opa-secret".into()),
            timeout_ms: 1000,
            ca_cert: None,
        }
    }

    const OPA_REQUEST: &[u8] = br#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"transfer","arguments":{"amount":250.5,"count":3,"approved":true,"tags":["x"],"memo":null}}}"#;

    /// Run one `tools/call` through an OPA evaluator and the sample
    /// `opa_allow_action.wasm` processor.
    async fn opa_result(
        response: wiremock::ResponseTemplate,
        posture: GovernancePosture,
    ) -> (FilterAction, AuditEvent) {
        let wasm = example_action("opa_allow_action.wasm");
        let server = opa_server(response).await;
        let state = EvaluatorState::new();
        state
            .load_opa_connections(&[opa_connection(&server.uri())])
            .unwrap();
        state.load_evaluators(vec![serde_json::from_value(serde_json::json!({
            "name": "tool-policy-gate",
            "trigger": {"method": "tools/call", "namespace": "finance"},
            "engine": {"type": "opa", "connection": "remote", "decision_path": "wanaku/tool_call/allow"},
            "processor": {"path": wasm},
        }))
        .unwrap()]);
        let request = request();
        let governance = GovernanceConfig {
            default: posture,
            ..GovernanceConfig::default()
        };
        let mut ctx = tools_call_context(&request, state, governance);
        ctx.set_metadata(wanaku_filters::MCP_NAME_KEY, "transfer");
        ctx.set_metadata(wanaku_types::NAMESPACE_METADATA_KEY, "finance");
        let mut body = Some(Bytes::from_static(OPA_REQUEST));
        let outcome = Box::pin(run_audited(&mut ctx, &mut body)).await;
        server.verify().await;
        outcome
    }

    /// An OPA server that expects one decision request with the documented input.
    async fn opa_server(response: wiremock::ResponseTemplate) -> wiremock::MockServer {
        use wiremock::matchers::{body_json, header, method, path};
        let server = wiremock::MockServer::start().await;
        // The input carries typed arguments and only the documented fields.
        wiremock::Mock::given(method("POST"))
            .and(path("/v1/data/wanaku/tool_call/allow"))
            .and(header("authorization", "Bearer opa-secret"))
            .and(body_json(serde_json::json!({"input": {
                "version": "wanaku.opa.input/v1",
                "method": "tools/call",
                "namespace": "finance",
                "tool_name": "transfer",
                "arguments": {"amount": 250.5, "count": 3, "approved": true, "tags": ["x"], "memo": null},
            }})))
            .respond_with(response)
            .expect(1)
            .mount(&server)
            .await;
        server
    }

    fn opa_response(result: &serde_json::Value) -> wiremock::ResponseTemplate {
        wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({ "result": result }))
    }

    #[tokio::test]
    #[ignore = "requires actions/dist built with cargo-component"]
    async fn opa_decisions_reach_processor_without_llm_connection() {
        for (response, allowed) in [
            (opa_response(&serde_json::json!(true)), true),
            (opa_response(&serde_json::json!(false)), false),
            (
                opa_response(&serde_json::json!({"allow": true, "reason": "ok"})),
                true,
            ),
            (
                opa_response(&serde_json::json!({"allow": false, "reason": "amount_over_limit"})),
                false,
            ),
        ] {
            let (result, event) =
                Box::pin(opa_result(response, GovernancePosture::default())).await;
            assert_eq!(continues(&result), allowed);
            assert_opa_decision_event(&event, allowed);
        }
    }

    /// An explicit policy denial is an evaluated decision, not a failure.
    fn assert_opa_decision_event(event: &AuditEvent, allowed: bool) {
        assert_eq!(event.reason_code, "evaluator_evaluated");
        assert_eq!(event.attributes["failure"], false);
        assert_eq!(event.attributes["engine"], "opa");
        assert_eq!(event.attributes["decision_path"], "wanaku/tool_call/allow");
        let decision = if allowed {
            AuditDecision::Allow
        } else {
            AuditDecision::Block
        };
        assert_eq!(event.decision, decision);
        assert!(!serde_json::to_string(event).unwrap().contains("opa-secret"));
    }

    #[tokio::test]
    #[ignore = "requires actions/dist built with cargo-component"]
    async fn opa_failures_follow_failure_policy() {
        for (response, reason) in opa_failure_cases() {
            for failure in [FailureBehavior::Deny, FailureBehavior::Allow] {
                let posture = GovernancePosture {
                    on_failure: failure,
                    ..GovernancePosture::default()
                };
                let (result, event) = Box::pin(opa_result(response.clone(), posture)).await;
                assert_eq!(
                    continues(&result),
                    failure == FailureBehavior::Allow,
                    "{reason}"
                );
                assert_eq!(event.reason_code, reason);
                assert_eq!(event.attributes["failure"], true);
            }
        }
    }

    /// OPA responses that fail, with the audit reason of each.
    fn opa_failure_cases() -> [(wiremock::ResponseTemplate, &'static str); 6] {
        [
            (
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})),
                "evaluator_decision_undefined",
            ),
            (
                opa_response(&serde_json::Value::Null),
                "evaluator_decision_invalid",
            ),
            (
                opa_response(&serde_json::json!({"allowed": true})),
                "evaluator_decision_invalid",
            ),
            (
                wiremock::ResponseTemplate::new(401),
                "evaluator_remote_auth_failed",
            ),
            (
                wiremock::ResponseTemplate::new(500),
                "evaluator_policy_error",
            ),
            (
                opa_response(&serde_json::json!(true)).set_delay(std::time::Duration::from_secs(3)),
                "evaluator_remote_timeout",
            ),
        ]
    }

    async fn llm_failure_result(
        response: wiremock::ResponseTemplate,
        posture: GovernancePosture,
    ) -> (FilterAction, AuditEvent) {
        // The processor never runs when the LLM call fails.
        let wasm = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pass.wat");
        let server = single_post_server(response).await;
        let state = EvaluatorState::new();
        state
            .load_llm_connections(vec![llm_connection(&server.uri(), "llm-secret-key")])
            .unwrap();
        state.load_evaluators(vec![serde_json::from_value(serde_json::json!({"name":"remote","trigger":{"method":"tools/call"},"engine":{"type":"llm","connection":"remote","operation":"classify","prompt":"test"},"processor":{"path":wasm}})).unwrap()]);
        let request = request();
        let governance = GovernanceConfig {
            default: posture,
            ..GovernanceConfig::default()
        };
        let mut ctx = tools_call_context(&request, state, governance);
        let mut body = Some(Bytes::from_static(TOOLS_CALL_BODY));
        let outcome = Box::pin(run_audited(&mut ctx, &mut body)).await;
        server.verify().await;
        outcome
    }

    #[tokio::test]
    async fn llm_failures_follow_failure_policy_without_exposing_secrets() {
        let upstream = "upstream-private-diagnostic";
        for (response, reason) in llm_failure_cases(upstream) {
            for failure in [FailureBehavior::Deny, FailureBehavior::Allow] {
                let posture = GovernancePosture {
                    on_failure: failure,
                    ..GovernancePosture::default()
                };
                let (result, event) = Box::pin(llm_failure_result(response.clone(), posture)).await;
                assert_eq!(
                    continues(&result),
                    failure == FailureBehavior::Allow,
                    "{reason}"
                );
                assert_eq!(event.reason_code, reason);
                assert_eq!(event.attributes["failure"], true);
                assert_hides_llm_details(&result, &event, upstream);
            }
        }
    }

    /// LLM responses that fail, each with the upstream text and its audit reason.
    fn llm_failure_cases(upstream: &str) -> [(wiremock::ResponseTemplate, &'static str); 4] {
        [
            (
                wiremock::ResponseTemplate::new(401).set_body_string(upstream),
                "evaluator_remote_auth_failed",
            ),
            (
                wiremock::ResponseTemplate::new(500).set_body_string(upstream),
                "evaluator_llm_failed",
            ),
            (
                wiremock::ResponseTemplate::new(200).set_body_string(upstream),
                "evaluator_llm_failed",
            ),
            (
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"detail": upstream})),
                "evaluator_llm_failed",
            ),
        ]
    }

    /// Neither the audit event nor the rejection shows the key or the upstream text.
    fn assert_hides_llm_details(result: &FilterAction, event: &AuditEvent, upstream: &str) {
        let serialized = serde_json::to_string(event).unwrap();
        assert!(!serialized.contains("llm-secret-key"));
        assert!(!serialized.contains(upstream));
        if let FilterAction::Reject(rejection) = result {
            let text = format!("{rejection:?}");
            assert!(!text.contains("llm-secret-key"));
            assert!(!text.contains(upstream));
        }
    }

    #[tokio::test]
    async fn opa_unavailable_is_a_failure() {
        let state = EvaluatorState::new();
        // Windows retries a refused connection for about two seconds, so the
        // default 1s test timeout would report a timeout instead.
        let connection = crate::config::OpaConnection {
            timeout_ms: 5000,
            ..opa_connection("http://127.0.0.1:9")
        };
        state.load_opa_connections(&[connection]).unwrap();
        let client = state.get_opa_client("remote").unwrap();
        let definition = crate::config::OpaDef {
            connection: "remote".into(),
            decision_path: "wanaku/allow".into(),
        };
        let result =
            crate::engines::opa::execute(&definition, &client, &serde_json::json!({})).await;
        assert_eq!(
            result,
            Err(crate::evaluation::EvaluationError::RemoteUnavailable)
        );
    }

    #[tokio::test]
    #[ignore = "requires actions/dist built with cargo-component"]
    async fn full_audit_queries_opa_without_enforcing_denial() {
        let posture = GovernancePosture {
            mode: EnforcementMode::Audit,
            audit_level: AuditLevel::Full,
            ..GovernancePosture::default()
        };
        let (result, event) = Box::pin(opa_result(
            opa_response(&serde_json::json!({"allow": false, "reason": "amount_over_limit"})),
            posture,
        ))
        .await;
        assert!(matches!(result, FilterAction::Continue));
        assert_eq!(event.attributes["would_be_action"], "block");
        assert_eq!(event.attributes["effective_action"], "pass");
    }
}
