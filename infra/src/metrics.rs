use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use dashmap::DashMap;
use serde::Serialize;

#[derive(Clone, Default)]
pub struct MetricsStore(Arc<StoreInner>);

#[derive(Default)]
struct StoreInner {
    collected_since: CollectedSince,
    filters: DashMap<String, FilterCounters>,
    evaluators: DashMap<String, EvaluatorCounters>,
    pipeline: PipelineCounters,
    gauges: GaugeValues,
    audit_storage_failures: AtomicCounter,
    governance: DashMap<(&'static str, GovernanceOutcome), AtomicCounter>,
}

/// The UTC time at which the counters started at zero.
struct CollectedSince(String);

impl Default for CollectedSince {
    fn default() -> Self {
        Self(wanaku_types::time::iso_now())
    }
}

// ---------------------------------------------------------------------------
// Atomic building blocks
// ---------------------------------------------------------------------------

#[derive(Default)]
struct AtomicCounter(AtomicU64);

impl AtomicCounter {
    fn increment(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
    fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

#[derive(Default)]
struct AtomicGauge(AtomicU64);

impl AtomicGauge {
    fn set(&self, value: u64) {
        self.0.store(value, Ordering::Relaxed);
    }
    fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

#[derive(Default)]
struct DurationAccumulator {
    count: AtomicU64,
    sum_ns: AtomicU64,
}

impl DurationAccumulator {
    fn record(&self, duration: Duration) {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "sub-second durations fit in u64 nanoseconds"
        )]
        let ns = duration.as_nanos() as u64;
        self.count.fetch_add(1, Ordering::Relaxed);
        self.sum_ns.fetch_add(ns, Ordering::Relaxed);
    }
    fn snapshot(&self) -> DurationSnapshot {
        let count = self.count.load(Ordering::Relaxed);
        let sum_ns = self.sum_ns.load(Ordering::Relaxed);
        let avg_ms = if count > 0 {
            (sum_ns as f64) / (count as f64) / 1_000_000.0
        } else {
            0.0
        };
        DurationSnapshot {
            count,
            total_ms: (sum_ns as f64) / 1_000_000.0,
            avg_ms,
        }
    }
}

// ---------------------------------------------------------------------------
// Per-filter counters
// ---------------------------------------------------------------------------

#[derive(Default)]
struct FilterCounters {
    requests_continue: AtomicCounter,
    requests_reject: AtomicCounter,
    requests_other: AtomicCounter,
    errors: AtomicCounter,
    duration: DurationAccumulator,
}

// ---------------------------------------------------------------------------
// Per-evaluator counters
// ---------------------------------------------------------------------------

#[derive(Default)]
struct EvaluatorCounters {
    decisions_pass: AtomicCounter,
    decisions_block: AtomicCounter,
    decisions_reject_malformed: AtomicCounter,
    decisions_warn: AtomicCounter,
    decisions_filter_tools: AtomicCounter,
    decisions_set_metadata: AtomicCounter,

    llm_calls_success: AtomicCounter,
    llm_calls_failure: AtomicCounter,
    llm_empty_results: AtomicCounter,
    llm_duration: DurationAccumulator,

    engine_llm_success: AtomicCounter,
    engine_llm_failure: AtomicCounter,
    engine_passthrough_success: AtomicCounter,
    engine_passthrough_failure: AtomicCounter,
    engine_typesafe_system_one_success: AtomicCounter,
    engine_typesafe_system_one_failure: AtomicCounter,
    engine_duration: DurationAccumulator,

    schema_validations_pass: AtomicCounter,
    schema_validations_fail: AtomicCounter,
    schema_retries_success: AtomicCounter,
    schema_retries_failure: AtomicCounter,

    wasm_executions: AtomicCounter,
    wasm_failures: AtomicCounter,
    wasm_duration: DurationAccumulator,
    wasm_not_found: AtomicCounter,

    pipeline_duration: DurationAccumulator,
}

impl FilterCounters {
    fn snapshot(&self) -> FilterSnapshot {
        FilterSnapshot {
            requests_continue: self.requests_continue.get(),
            requests_reject: self.requests_reject.get(),
            requests_other: self.requests_other.get(),
            errors: self.errors.get(),
            duration: self.duration.snapshot(),
        }
    }
}

impl EvaluatorCounters {
    fn snapshot(&self) -> EvaluatorSnapshot {
        EvaluatorSnapshot {
            decisions: self.decision_snapshot(),
            llm: self.llm_snapshot(),
            engine: self.engine_snapshot(),
            schema: SchemaSnapshot {
                validations_pass: self.schema_validations_pass.get(),
                validations_fail: self.schema_validations_fail.get(),
                retries_success: self.schema_retries_success.get(),
                retries_failure: self.schema_retries_failure.get(),
            },
            wasm: WasmSnapshot {
                executions: self.wasm_executions.get(),
                failures: self.wasm_failures.get(),
                not_found: self.wasm_not_found.get(),
                duration: self.wasm_duration.snapshot(),
            },
            pipeline_duration: self.pipeline_duration.snapshot(),
        }
    }

    fn decision_snapshot(&self) -> DecisionSnapshot {
        DecisionSnapshot {
            pass: self.decisions_pass.get(),
            block: self.decisions_block.get(),
            reject_malformed: self.decisions_reject_malformed.get(),
            warn: self.decisions_warn.get(),
            filter_tools: self.decisions_filter_tools.get(),
            set_metadata: self.decisions_set_metadata.get(),
        }
    }

    fn llm_snapshot(&self) -> LlmSnapshot {
        LlmSnapshot {
            calls_success: self.llm_calls_success.get(),
            calls_failure: self.llm_calls_failure.get(),
            empty_results: self.llm_empty_results.get(),
            duration: self.llm_duration.snapshot(),
        }
    }

    fn engine_snapshot(&self) -> EngineSnapshot {
        EngineSnapshot {
            llm_success: self.engine_llm_success.get(),
            llm_failure: self.engine_llm_failure.get(),
            passthrough_success: self.engine_passthrough_success.get(),
            passthrough_failure: self.engine_passthrough_failure.get(),
            typesafe_system_one_success: self.engine_typesafe_system_one_success.get(),
            typesafe_system_one_failure: self.engine_typesafe_system_one_failure.get(),
            duration: self.engine_duration.snapshot(),
        }
    }
}

// ---------------------------------------------------------------------------
// Pipeline-level counters (not per-evaluator)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct PipelineCounters {
    trigger_matches: AtomicCounter,
    trigger_misses: AtomicCounter,
    skipped_no_method: AtomicCounter,
    skipped_no_state: AtomicCounter,
    skipped_no_match: AtomicCounter,
    skipped_no_registry: AtomicCounter,
    skipped_no_interactions: AtomicCounter,
}

impl PipelineCounters {
    fn snapshot(&self) -> PipelineSnapshot {
        PipelineSnapshot {
            trigger_matches: self.trigger_matches.get(),
            trigger_misses: self.trigger_misses.get(),
            skipped_no_method: self.skipped_no_method.get(),
            skipped_no_state: self.skipped_no_state.get(),
            skipped_no_match: self.skipped_no_match.get(),
            skipped_no_registry: self.skipped_no_registry.get(),
            skipped_no_interactions: self.skipped_no_interactions.get(),
        }
    }
}

// ---------------------------------------------------------------------------
// Gauge values
// ---------------------------------------------------------------------------

#[derive(Default)]
struct GaugeValues {
    evaluators_loaded: AtomicGauge,
    wasm_compiled: AtomicGauge,
}

// ---------------------------------------------------------------------------
// Recording API
// ---------------------------------------------------------------------------

pub enum FilterResult {
    Continue,
    Reject,
    Other,
    Error,
}

pub enum SkipReason {
    MissingMethod,
    MissingState,
    Unmatched,
    MissingRegistry,
    MissingInteractions,
}

/// Fixed outcome dimensions; request identifiers and namespace names are excluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum GovernanceOutcome {
    EnforcedAllow,
    EnforcedDeny,
    AuditAllow,
    AuditDeny,
    AuditSkipped,
    NoMatchAllow,
    NoMatchDeny,
    FailOpen,
    FailClosed,
    Disabled,
}

impl MetricsStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_filter_result(&self, filter: &str, result: &FilterResult, duration: Duration) {
        let counters = self.0.filters.entry(filter.to_owned()).or_default();
        match result {
            FilterResult::Continue => counters.requests_continue.increment(),
            FilterResult::Reject => counters.requests_reject.increment(),
            FilterResult::Other => counters.requests_other.increment(),
            FilterResult::Error => counters.errors.increment(),
        }
        counters.duration.record(duration);
    }

    pub fn record_governance(
        &self,
        mode: wanaku_types::governance::EnforcementMode,
        outcome: GovernanceOutcome,
    ) {
        use wanaku_types::governance::EnforcementMode;
        let mode = match mode {
            EnforcementMode::Enforce => "enforce",
            EnforcementMode::Audit => "audit",
            EnforcementMode::Disabled => "disabled",
        };
        self.0
            .governance
            .entry((mode, outcome))
            .or_default()
            .increment();
    }

    pub fn record_evaluator_decision(&self, evaluator: &str, action: &str) {
        let counters = self.0.evaluators.entry(evaluator.to_owned()).or_default();
        match action {
            "pass" => counters.decisions_pass.increment(),
            "block" => counters.decisions_block.increment(),
            "reject_malformed" => counters.decisions_reject_malformed.increment(),
            "warn" => counters.decisions_warn.increment(),
            "filter_tools" => counters.decisions_filter_tools.increment(),
            "set_metadata" => counters.decisions_set_metadata.increment(),
            _ => {}
        }
    }

    pub fn record_llm_call(&self, evaluator: &str, success: bool, duration: Duration) {
        let counters = self.0.evaluators.entry(evaluator.to_owned()).or_default();
        if success {
            counters.llm_calls_success.increment();
        } else {
            counters.llm_calls_failure.increment();
        }
        counters.llm_duration.record(duration);
    }

    pub fn record_llm_empty_result(&self, evaluator: &str) {
        let counters = self.0.evaluators.entry(evaluator.to_owned()).or_default();
        counters.llm_empty_results.increment();
    }

    pub fn record_evaluation_engine(
        &self,
        evaluator: &str,
        engine: &str,
        success: bool,
        duration: Duration,
    ) {
        let counters = self.0.evaluators.entry(evaluator.to_owned()).or_default();
        match (engine, success) {
            ("llm", true) => counters.engine_llm_success.increment(),
            ("llm", false) => counters.engine_llm_failure.increment(),
            ("passthrough", true) => counters.engine_passthrough_success.increment(),
            ("passthrough", false) => counters.engine_passthrough_failure.increment(),
            ("typesafe-system-one", true) => {
                counters.engine_typesafe_system_one_success.increment()
            }
            ("typesafe-system-one", false) => {
                counters.engine_typesafe_system_one_failure.increment()
            }
            _ => {}
        }
        counters.engine_duration.record(duration);
    }

    pub fn record_schema_validation(&self, evaluator: &str, passed: bool) {
        let counters = self.0.evaluators.entry(evaluator.to_owned()).or_default();
        if passed {
            counters.schema_validations_pass.increment();
        } else {
            counters.schema_validations_fail.increment();
        }
    }

    pub fn record_schema_retry(&self, evaluator: &str, success: bool) {
        let counters = self.0.evaluators.entry(evaluator.to_owned()).or_default();
        if success {
            counters.schema_retries_success.increment();
        } else {
            counters.schema_retries_failure.increment();
        }
    }

    pub fn record_wasm_execution(&self, evaluator: &str, duration: Duration) {
        let counters = self.0.evaluators.entry(evaluator.to_owned()).or_default();
        counters.wasm_executions.increment();
        counters.wasm_duration.record(duration);
    }

    /// Counts a processor that did not instantiate or did not complete.
    pub fn record_wasm_failure(&self, evaluator: &str) {
        let counters = self.0.evaluators.entry(evaluator.to_owned()).or_default();
        counters.wasm_failures.increment();
    }

    pub fn record_wasm_not_found(&self, evaluator: &str) {
        let counters = self.0.evaluators.entry(evaluator.to_owned()).or_default();
        counters.wasm_not_found.increment();
    }

    pub fn record_pipeline_duration(&self, evaluator: &str, duration: Duration) {
        let counters = self.0.evaluators.entry(evaluator.to_owned()).or_default();
        counters.pipeline_duration.record(duration);
    }

    pub fn record_trigger_match(&self, matched: bool) {
        if matched {
            self.0.pipeline.trigger_matches.increment();
        } else {
            self.0.pipeline.trigger_misses.increment();
        }
    }

    pub fn record_skip(&self, reason: &SkipReason) {
        match reason {
            SkipReason::MissingMethod => self.0.pipeline.skipped_no_method.increment(),
            SkipReason::MissingState => self.0.pipeline.skipped_no_state.increment(),
            SkipReason::Unmatched => self.0.pipeline.skipped_no_match.increment(),
            SkipReason::MissingRegistry => self.0.pipeline.skipped_no_registry.increment(),
            SkipReason::MissingInteractions => self.0.pipeline.skipped_no_interactions.increment(),
        }
    }

    pub fn set_evaluators_loaded(&self, count: u64) {
        self.0.gauges.evaluators_loaded.set(count);
    }

    pub fn set_wasm_compiled(&self, count: u64) {
        self.0.gauges.wasm_compiled.set(count);
    }

    #[must_use]
    pub fn snapshot(&self) -> MetricsSnapshot {
        let filters = self
            .0
            .filters
            .iter()
            .map(|entry| (entry.key().clone(), entry.value().snapshot()))
            .collect();
        let evaluators = self
            .0
            .evaluators
            .iter()
            .map(|entry| (entry.key().clone(), entry.value().snapshot()))
            .collect();

        let g = &self.0.gauges;
        MetricsSnapshot {
            collected_since: self.0.collected_since.0.clone(),
            evaluator_governance: self.governance_snapshot(),
            filters,
            evaluators,
            pipeline: self.0.pipeline.snapshot(),
            gauges: GaugeSnapshot {
                evaluators_loaded: g.evaluators_loaded.get(),
                wasm_compiled: g.wasm_compiled.get(),
            },
            audit: AuditSnapshot {
                storage_failures: self.0.audit_storage_failures.get(),
            },
        }
    }

    fn governance_snapshot(&self) -> Vec<GovernanceMetric> {
        self.0
            .governance
            .iter()
            .map(|entry| GovernanceMetric {
                mode: entry.key().0.to_owned(),
                outcome: entry.key().1,
                count: entry.value().get(),
            })
            .collect()
    }
}

impl wanaku_types::audit::AuditFailureObserver for MetricsStore {
    fn record_storage_failure(&self) {
        self.0.audit_storage_failures.increment();
    }
}

// ---------------------------------------------------------------------------
// Serializable snapshots
// ---------------------------------------------------------------------------

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct GovernanceMetric {
    pub mode: String,
    pub outcome: GovernanceOutcome,
    pub count: u64,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct MetricsSnapshot {
    /// UTC time in RFC 3339 format at which the counters started at zero.
    pub collected_since: String,
    pub evaluator_governance: Vec<GovernanceMetric>,
    pub filters: HashMap<String, FilterSnapshot>,
    pub evaluators: HashMap<String, EvaluatorSnapshot>,
    pub pipeline: PipelineSnapshot,
    pub gauges: GaugeSnapshot,
    pub audit: AuditSnapshot,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct AuditSnapshot {
    pub storage_failures: u64,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct FilterSnapshot {
    pub requests_continue: u64,
    pub requests_reject: u64,
    pub requests_other: u64,
    pub errors: u64,
    pub duration: DurationSnapshot,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct DurationSnapshot {
    pub count: u64,
    pub total_ms: f64,
    pub avg_ms: f64,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct EvaluatorSnapshot {
    pub decisions: DecisionSnapshot,
    pub engine: EngineSnapshot,
    pub llm: LlmSnapshot,
    pub schema: SchemaSnapshot,
    pub wasm: WasmSnapshot,
    pub pipeline_duration: DurationSnapshot,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct EngineSnapshot {
    pub llm_success: u64,
    pub llm_failure: u64,
    pub passthrough_success: u64,
    pub passthrough_failure: u64,
    pub typesafe_system_one_success: u64,
    pub typesafe_system_one_failure: u64,
    pub duration: DurationSnapshot,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct DecisionSnapshot {
    pub pass: u64,
    pub block: u64,
    pub reject_malformed: u64,
    pub warn: u64,
    pub filter_tools: u64,
    pub set_metadata: u64,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct LlmSnapshot {
    pub calls_success: u64,
    pub calls_failure: u64,
    pub empty_results: u64,
    pub duration: DurationSnapshot,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct SchemaSnapshot {
    pub validations_pass: u64,
    pub validations_fail: u64,
    pub retries_success: u64,
    pub retries_failure: u64,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct WasmSnapshot {
    pub executions: u64,
    /// Executions in which the module did not instantiate or did not complete.
    pub failures: u64,
    /// Requests for which no compiled module was available.
    pub not_found: u64,
    pub duration: DurationSnapshot,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PipelineSnapshot {
    pub trigger_matches: u64,
    pub trigger_misses: u64,
    pub skipped_no_method: u64,
    pub skipped_no_state: u64,
    pub skipped_no_match: u64,
    pub skipped_no_registry: u64,
    pub skipped_no_interactions: u64,
}

#[derive(Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct GaugeSnapshot {
    pub evaluators_loaded: u64,
    pub wasm_compiled: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn governance_counters_separate_modes_and_share_clones() {
        use wanaku_types::governance::EnforcementMode;
        let store = MetricsStore::new();
        store.record_governance(EnforcementMode::Enforce, GovernanceOutcome::FailClosed);
        store
            .clone()
            .record_governance(EnforcementMode::Enforce, GovernanceOutcome::FailClosed);
        store.record_governance(EnforcementMode::Audit, GovernanceOutcome::AuditDeny);
        let snapshot = store.snapshot();
        assert_eq!(snapshot.evaluator_governance.len(), 2);
        let enforced = snapshot
            .evaluator_governance
            .iter()
            .find(|m| m.mode == "enforce")
            .unwrap();
        assert_eq!(enforced.outcome, GovernanceOutcome::FailClosed);
        assert_eq!(enforced.count, 2);
        assert_eq!(
            snapshot
                .evaluator_governance
                .iter()
                .find(|m| m.mode == "audit")
                .unwrap()
                .count,
            1
        );
    }

    #[test]
    fn filter_result_recording() {
        let store = MetricsStore::new();
        store.record_filter_result(
            "test_filter",
            &FilterResult::Continue,
            Duration::from_millis(1),
        );
        store.record_filter_result(
            "test_filter",
            &FilterResult::Continue,
            Duration::from_millis(2),
        );
        store.record_filter_result(
            "test_filter",
            &FilterResult::Reject,
            Duration::from_millis(3),
        );

        let snap = store.snapshot();
        let f = &snap.filters["test_filter"];
        assert_eq!(f.requests_continue, 2);
        assert_eq!(f.requests_reject, 1);
        assert_eq!(f.errors, 0);
        assert_eq!(f.duration.count, 3);
    }

    #[test]
    fn evaluator_decision_recording() {
        let store = MetricsStore::new();
        store.record_evaluator_decision("eval-1", "pass");
        store.record_evaluator_decision("eval-1", "pass");
        store.record_evaluator_decision("eval-1", "block");
        store.record_evaluator_decision("eval-1", "warn");

        let snap = store.snapshot();
        let e = &snap.evaluators["eval-1"];
        assert_eq!(e.decisions.pass, 2);
        assert_eq!(e.decisions.block, 1);
        assert_eq!(e.decisions.warn, 1);
        assert_eq!(e.decisions.filter_tools, 0);
    }

    #[test]
    fn llm_call_recording() {
        let store = MetricsStore::new();
        store.record_llm_call("eval-1", true, Duration::from_millis(500));
        store.record_llm_call("eval-1", false, Duration::from_millis(100));
        store.record_llm_empty_result("eval-1");

        let snap = store.snapshot();
        let e = &snap.evaluators["eval-1"];
        assert_eq!(e.llm.calls_success, 1);
        assert_eq!(e.llm.calls_failure, 1);
        assert_eq!(e.llm.empty_results, 1);
        assert_eq!(e.llm.duration.count, 2);
    }

    #[test]
    fn schema_and_wasm_recording() {
        let store = MetricsStore::new();
        store.record_schema_validation("eval-1", true);
        store.record_schema_validation("eval-1", false);
        store.record_schema_retry("eval-1", true);
        store.record_wasm_execution("eval-1", Duration::from_millis(5));
        store.record_wasm_failure("eval-1");
        store.record_wasm_not_found("eval-2");

        let snap = store.snapshot();
        let e1 = &snap.evaluators["eval-1"];
        assert_eq!(e1.schema.validations_pass, 1);
        assert_eq!(e1.schema.validations_fail, 1);
        assert_eq!(e1.schema.retries_success, 1);
        assert_eq!(e1.wasm.executions, 1);
        assert_eq!(e1.wasm.failures, 1);

        let e2 = &snap.evaluators["eval-2"];
        assert_eq!(e2.wasm.not_found, 1);
    }

    #[test]
    fn pipeline_skip_recording() {
        let store = MetricsStore::new();
        store.record_skip(&SkipReason::MissingMethod);
        store.record_skip(&SkipReason::Unmatched);
        store.record_skip(&SkipReason::Unmatched);
        store.record_trigger_match(true);
        store.record_trigger_match(false);

        let snap = store.snapshot();
        assert_eq!(snap.pipeline.skipped_no_method, 1);
        assert_eq!(snap.pipeline.skipped_no_match, 2);
        assert_eq!(snap.pipeline.trigger_matches, 1);
        assert_eq!(snap.pipeline.trigger_misses, 1);
    }

    #[test]
    fn gauge_values() {
        let store = MetricsStore::new();
        store.set_evaluators_loaded(3);
        store.set_wasm_compiled(2);

        let snap = store.snapshot();
        assert_eq!(snap.gauges.evaluators_loaded, 3);
        assert_eq!(snap.gauges.wasm_compiled, 2);
    }

    #[test]
    fn duration_avg_calculation() {
        let store = MetricsStore::new();
        store.record_filter_result("f", &FilterResult::Continue, Duration::from_millis(10));
        store.record_filter_result("f", &FilterResult::Continue, Duration::from_millis(20));

        let snap = store.snapshot();
        let d = &snap.filters["f"].duration;
        assert_eq!(d.count, 2);
        assert!((d.avg_ms - 15.0).abs() < 0.1);
    }

    #[test]
    fn collection_start_is_stable_across_snapshots_and_clones() {
        let store = MetricsStore::new();
        let since = store.snapshot().collected_since;
        assert!(
            time::OffsetDateTime::parse(&since, &time::format_description::well_known::Rfc3339)
                .is_ok(),
            "{since}"
        );
        store.record_evaluator_decision("eval-1", "pass");
        assert_eq!(store.clone().snapshot().collected_since, since);
    }

    #[test]
    fn empty_snapshot() {
        let store = MetricsStore::new();
        let snap = store.snapshot();
        assert!(snap.filters.is_empty());
        assert!(snap.evaluators.is_empty());
        assert_eq!(snap.gauges.evaluators_loaded, 0);
        assert_eq!(snap.audit.storage_failures, 0);
    }

    #[test]
    fn separate_filters_tracked_independently() {
        let store = MetricsStore::new();
        store.record_filter_result(
            "filter_a",
            &FilterResult::Continue,
            Duration::from_millis(1),
        );
        store.record_filter_result("filter_b", &FilterResult::Reject, Duration::from_millis(2));

        let snap = store.snapshot();
        assert_eq!(snap.filters["filter_a"].requests_continue, 1);
        assert_eq!(snap.filters["filter_a"].requests_reject, 0);
        assert_eq!(snap.filters["filter_b"].requests_continue, 0);
        assert_eq!(snap.filters["filter_b"].requests_reject, 1);
    }
}
