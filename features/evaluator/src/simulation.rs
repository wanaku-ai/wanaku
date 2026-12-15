//! Transient evaluator preparation and execution without external calls or activation.
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use wanaku_infra::registry::RuntimeRegistry;
use wanaku_types::interactions::InMemoryInteractionStore;
use wanaku_types::mcp::McpContext;

use crate::config::{EvaluationEngine, EvaluatorDef};
pub use crate::engine::ProcessorLimits as SimulationLimits;
use crate::engine::{CompiledEvaluator, ExecutionContext};
use crate::evaluation::EvaluationError;
use crate::outcome::{EvaluatorFailure, Outcome, Skip};
use crate::schema::CompiledSchema;
use crate::state::EvaluatorState;

#[derive(Debug, Clone)]
pub struct ValidationIssue {
    pub evaluator_index: usize,
    pub reason_code: &'static str,
}

struct PreparedEvaluator {
    definition: EvaluatorDef,
    processor: Arc<CompiledEvaluator>,
    schema: Option<Arc<CompiledSchema>>,
}

pub struct PreparedEvaluators {
    evaluators: Vec<PreparedEvaluator>,
    limits: SimulationLimits,
}

pub struct SimulationInput<'a> {
    pub method: &'a str,
    pub namespace: &'a str,
    pub target: Option<&'a str>,
    pub arguments: &'a HashMap<String, String>,
}

#[derive(Debug)]
pub struct SimulationOutcome {
    pub evaluator: Option<String>,
    pub engine: Option<&'static str>,
    pub outcome: Outcome,
}

fn validation_codes(state: &EvaluatorState, definition: &EvaluatorDef) -> Vec<&'static str> {
    let definitions = std::slice::from_ref(definition);
    let mut codes = Vec::new();
    if crate::state::validate_evaluator_names(definitions).is_err() {
        codes.push("evaluator_name_invalid");
    }
    if crate::state::validate_triggers(definitions).is_err() {
        codes.push("evaluator_trigger_invalid");
    }
    if cfg!(not(feature = "patronus")) && matches!(definition.engine, EvaluationEngine::Patronus(_))
    {
        codes.push("evaluator_engine_unavailable");
    } else if state.validate_engines(definitions).is_err() {
        codes.push("evaluator_connection_unavailable");
    }
    codes
}

fn prepare_schema(
    engine: &EvaluationEngine,
    codes: &mut Vec<&'static str>,
) -> Option<Arc<CompiledSchema>> {
    match engine {
        EvaluationEngine::Llm(llm) => llm.result_schema.as_ref().and_then(|value| {
            let compiled = CompiledSchema::compile_offline(value).map(Arc::new);
            if compiled.is_none() {
                codes.push("evaluator_schema_invalid");
            }
            compiled
        }),
        _ => None,
    }
}

fn prepare_definition(definition: EvaluatorDef) -> Result<PreparedEvaluator, Vec<&'static str>> {
    let mut codes = Vec::new();
    let schema = prepare_schema(&definition.engine, &mut codes);
    let processor = std::fs::metadata(&definition.processor.path)
        .ok()
        .filter(|metadata| metadata.is_file() && metadata.len() <= 16 * 1024 * 1024)
        .and_then(|_| {
            CompiledEvaluator::from_file(&definition.name, &definition.processor.path).ok()
        });
    if definition.engine.supports_offline_simulation()
        && processor
            .as_ref()
            .is_some_and(|processor| !processor.supports_simulation())
    {
        codes.push("evaluator_processor_capability_unsupported");
    }
    if processor.is_none() {
        codes.push("evaluator_processor_invalid");
    }
    match processor {
        Some(processor) if codes.is_empty() => Ok(PreparedEvaluator {
            definition,
            processor: Arc::new(processor),
            schema,
        }),
        _ => Err(codes),
    }
}

fn reuse_active(
    state: &EvaluatorState,
    definitions: &[EvaluatorDef],
) -> Option<PreparedEvaluators> {
    let snapshot = state.try_active_config().ok()?;
    if snapshot.invalid_reason.is_some()
        || serde_json::to_value(definitions).ok()?
            != serde_json::to_value(snapshot.list_evaluators()).ok()?
    {
        return None;
    }
    let evaluators = definitions
        .iter()
        .map(|definition| {
            let processor = snapshot.get_compiled(&definition.processor.path)?;
            if definition.engine.supports_offline_simulation() && !processor.supports_simulation() {
                return None;
            }
            Some(PreparedEvaluator {
                definition: definition.clone(),
                processor,
                schema: snapshot.get_compiled_schema(&definition.name),
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some(PreparedEvaluators {
        evaluators,
        limits: SimulationLimits::default(),
    })
}

/// Validate every definition and compile transient processors. Never activate a revision.
pub fn prepare(
    state: &EvaluatorState,
    definitions: Vec<EvaluatorDef>,
) -> Result<PreparedEvaluators, Vec<ValidationIssue>> {
    if let Some(prepared) = reuse_active(state, &definitions) {
        return Ok(prepared);
    }
    let mut issues = Vec::new();
    let mut names = HashSet::new();
    let mut evaluators = Vec::new();
    for (index, definition) in definitions.into_iter().enumerate() {
        let mut codes = validation_codes(state, &definition);
        if !names.insert(definition.name.clone()) {
            codes.push("evaluator_name_invalid");
        }
        match prepare_definition(definition) {
            Ok(evaluator) => evaluators.push(evaluator),
            Err(preparation) => codes.extend(preparation),
        }
        issues.extend(codes.into_iter().map(|reason_code| ValidationIssue {
            evaluator_index: index,
            reason_code,
        }));
    }
    if issues.is_empty() {
        Ok(PreparedEvaluators {
            evaluators,
            limits: SimulationLimits::default(),
        })
    } else {
        Err(issues)
    }
}

impl SimulationOutcome {
    fn new(evaluator: Option<&EvaluatorDef>, outcome: Outcome) -> Self {
        Self {
            evaluator: evaluator.map(|definition| definition.name.clone()),
            engine: evaluator.map(|definition| definition.engine.kind()),
            outcome,
        }
    }

    /// Stable simulation reason code for the evaluator stage.
    pub const fn reason_code(&self) -> &'static str {
        match &self.outcome {
            Outcome::NoMatch => "evaluator_not_matched",
            Outcome::Skipped(Skip::LocalEngineNotSimulated) => "evaluator_local_engine_skipped",
            Outcome::Skipped(_) => "evaluator_external_engine_skipped",
            Outcome::Failure(EvaluatorFailure::Processor(_)) => "evaluator_processor_failed",
            Outcome::Failure(failure) => failure.reason_code(),
            Outcome::Unavailable(_) => "evaluator_configuration_unavailable",
            Outcome::Evaluated { .. } => "evaluator_simulated",
        }
    }
}

impl PreparedEvaluators {
    #[must_use]
    pub const fn with_limits(mut self, limits: SimulationLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Execute the first matching processor with external engines suppressed.
    pub fn evaluate(
        &self,
        input: &SimulationInput<'_>,
        registry: &RuntimeRegistry,
    ) -> SimulationOutcome {
        self.evaluate_with_limits(input, registry, self.limits)
    }

    pub fn evaluate_with_limits(
        &self,
        input: &SimulationInput<'_>,
        registry: &RuntimeRegistry,
        limits: SimulationLimits,
    ) -> SimulationOutcome {
        let evaluator = self.evaluators.iter().find(|evaluator| {
            evaluator
                .definition
                .trigger
                .matches(input.method, input.namespace)
        });
        let Some(evaluator) = evaluator else {
            return SimulationOutcome::new(None, Outcome::NoMatch);
        };
        let engine = &evaluator.definition.engine;
        if !engine.supports_offline_simulation() {
            let reason = if engine.is_external() {
                Skip::ExternalEngineNotSimulated
            } else {
                Skip::LocalEngineNotSimulated
            };
            return SimulationOutcome::new(Some(&evaluator.definition), Outcome::Skipped(reason));
        }
        Self::run_processor(evaluator, input, registry, limits)
    }

    fn run_processor(
        evaluator: &PreparedEvaluator,
        input: &SimulationInput<'_>,
        registry: &RuntimeRegistry,
        limits: SimulationLimits,
    ) -> SimulationOutcome {
        let definition = Some(&evaluator.definition);
        let Some(context) = Self::processor_context(input) else {
            return SimulationOutcome::new(
                definition,
                Outcome::Failure(EvaluatorFailure::Engine(EvaluationError::Internal)),
            );
        };
        let execution = ExecutionContext {
            scope: Default::default(),
            copy_grant: None,
            registry: registry.clone(),
            interactions: InMemoryInteractionStore::new(1),
            compiled_schema: evaluator.schema.clone(),
            allow_side_effects: false,
            mode: crate::engine::ExecutionMode::Simulation,
            limits: Some(limits),
        };
        let outcome = match evaluator.processor.evaluate(execution, context) {
            Ok(result) => Outcome::Evaluated {
                action: result.action,
                side_effects_suppressed: result.side_effects_suppressed,
            },
            Err(error) => Outcome::Failure(EvaluatorFailure::Processor(error)),
        };
        SimulationOutcome::new(definition, outcome)
    }

    fn processor_context(
        input: &SimulationInput<'_>,
    ) -> Option<crate::wit_types::EvaluationContext> {
        let mcp = McpContext::new(input.method, input.target, input.arguments, &[], &[]);
        Some(crate::wit_types::EvaluationContext {
            method: input.method.to_owned(),
            namespace: input.namespace.to_owned(),
            tool_name: input.target.map(str::to_owned),
            arguments: input
                .arguments
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
            llm_result: crate::evaluation::passthrough_input(&mcp).ok()?,
            conversation_id: input
                .arguments
                .get(wanaku_types::correlation::REQUEST_ID_ARG)
                .cloned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::action::ActionResult;
    use crate::config::{ProcessorRef, TriggerDef};

    fn definition(method: &str) -> EvaluatorDef {
        EvaluatorDef {
            name: "test".to_owned(),
            trigger: TriggerDef {
                method: method.to_owned(),
                namespace: None,
            },
            engine: EvaluationEngine::Passthrough,
            processor: ProcessorRef {
                path: std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/fuel-exhaustion.wat"),
            },
        }
    }

    #[test]
    fn preparation_aggregates_safe_issues_without_activation() {
        let state = EvaluatorState::new();
        let before = state.active_config().revision_id;
        let mut invalid = definition("");
        invalid.name.clear();
        invalid.processor.path = "/secret/config/invalid.wasm".into();
        let issues = prepare(&state, vec![invalid])
            .err()
            .expect("invalid configuration rejected");
        assert_eq!(issues.len(), 3);
        assert!(issues.iter().all(|issue| issue.evaluator_index == 0));
        assert!(!format!("{issues:?}").contains("secret"));
        assert_eq!(state.active_config().revision_id, before);
        assert!(state.list_evaluators().is_empty());
    }

    #[test]
    fn external_engine_is_skipped_before_processor_execution() {
        let state = EvaluatorState::new();
        state
            .load_llm_connections(vec![crate::config::LlmConnection {
                name: "remote".to_owned(),
                model: "test".to_owned(),
                url: "http://127.0.0.1:1".to_owned(),
                api_key: "secret".to_owned(),
            }])
            .unwrap();
        let mut def = definition("resources/read");
        def.engine = EvaluationEngine::Llm(crate::config::LlmDef {
            connection: "remote".to_owned(),
            prompt: "secret".to_owned(),
            operation: crate::config::LlmOperation::Classify,
            result_schema: None,
        });
        let prepared = prepare(&state, vec![def]).expect("valid evaluator");
        let arguments = HashMap::new();
        let result = prepared.evaluate(
            &SimulationInput {
                method: "resources/read",
                namespace: "default",
                target: Some("uri"),
                arguments: &arguments,
            },
            &RuntimeRegistry::new(),
        );
        assert_eq!(result.reason_code(), "evaluator_external_engine_skipped");
        assert!(result.outcome.action().is_none());
    }

    const SKIPPED: &str = "evaluator_external_engine_skipped";

    /// Every engine type with its expected simulation reason code.
    const ENGINE_CASES: [(&str, &str); 5] = [
        (
            r#"{"type":"llm","connection":"remote","operation":"classify","prompt":"p"}"#,
            SKIPPED,
        ),
        (
            r#"{"type":"typesafe-system-one","connection":"remote","noul":{"id":"n","instructions":"i"}}"#,
            SKIPPED,
        ),
        (
            r#"{"type":"opa","connection":"remote","decision_path":"wanaku/allow"}"#,
            SKIPPED,
        ),
        (r#"{"type":"passthrough"}"#, "evaluator_simulated"),
        (
            r#"{"type":"patronus","model":"tiger-guard","model_dir":"models/tiger"}"#,
            "evaluator_local_engine_skipped",
        ),
    ];

    fn remote_connection_state() -> EvaluatorState {
        let state = EvaluatorState::new();
        state
            .load_llm_connections(vec![crate::config::LlmConnection {
                name: "remote".to_owned(),
                model: "test".to_owned(),
                url: "http://127.0.0.1:1".to_owned(),
                api_key: "secret".to_owned(),
            }])
            .unwrap();
        state
            .load_system_one_connections(vec![crate::config::SystemOneConnection {
                name: "remote".to_owned(),
                model: "test".to_owned(),
                url: "http://127.0.0.1:1".to_owned(),
                api_key: "secret".to_owned(),
            }])
            .unwrap();
        state
            .load_opa_connections(&[crate::config::OpaConnection {
                name: "remote".to_owned(),
                url: "http://127.0.0.1:1".to_owned(),
                token: None,
                timeout_ms: 1000,
                ca_cert: None,
            }])
            .unwrap();
        state
    }

    #[test]
    fn simulation_admits_only_engines_that_support_offline_simulation() {
        let state = remote_connection_state();
        let arguments = HashMap::new();
        for (engine, expected) in ENGINE_CASES {
            let mut def = definition("tools/call");
            def.processor.path =
                std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pass.wat");
            def.engine = serde_json::from_str(engine).expect("valid engine");
            let kind = def.engine.kind();
            if cfg!(not(feature = "patronus")) && kind == "patronus" {
                // See `simulation_rejects_patronus_without_build_support`.
                continue;
            }
            let prepared = prepare(&state, vec![def]).expect("valid evaluator");
            let result = prepared.evaluate(
                &SimulationInput {
                    method: "tools/call",
                    namespace: "default",
                    target: Some("tool"),
                    arguments: &arguments,
                },
                &RuntimeRegistry::new(),
            );
            assert_eq!(result.reason_code(), expected, "{kind}");
            assert_eq!(result.engine, Some(kind));
        }
    }

    #[cfg(not(feature = "patronus"))]
    #[test]
    fn simulation_rejects_patronus_without_build_support() {
        let mut def = definition("tools/call");
        def.processor.path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pass.wat");
        def.engine = serde_json::from_str(
            r#"{"type":"patronus","model":"tiger-guard","model_dir":"models/tiger"}"#,
        )
        .expect("valid engine");
        let issues = prepare(&EvaluatorState::new(), vec![def])
            .err()
            .expect("Patronus is rejected");
        let codes: Vec<_> = issues.iter().map(|issue| issue.reason_code).collect();
        assert_eq!(codes, ["evaluator_engine_unavailable"]);
    }

    #[test]
    fn passthrough_prompt_processor_is_fuel_bounded() {
        let prepared = prepare(&EvaluatorState::new(), vec![definition("prompts/get")])
            .expect("valid evaluator");
        let arguments = HashMap::new();
        let result = prepared.evaluate(
            &SimulationInput {
                method: "prompts/get",
                namespace: "default",
                target: Some("prompt"),
                arguments: &arguments,
            },
            &RuntimeRegistry::new(),
        );
        assert_eq!(result.reason_code(), "evaluator_processor_failed");
    }

    #[test]
    fn resource_passthrough_proposes_pass_without_changing_state() {
        let state = EvaluatorState::new();
        let mut def = definition("resources/read");
        def.processor.path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pass.wat");
        let prepared = prepare(&state, vec![def]).expect("valid evaluator");
        let arguments = HashMap::new();
        let result = prepared.evaluate(
            &SimulationInput {
                method: "resources/read",
                namespace: "default",
                target: Some("test://uri"),
                arguments: &arguments,
            },
            &RuntimeRegistry::new(),
        );
        assert_eq!(result.reason_code(), "evaluator_simulated");
        assert!(matches!(result.outcome.action(), Some(ActionResult::Pass)));
        assert!(state.list_evaluators().is_empty());
        assert_eq!(state.active_config().revision_id, None);
    }

    #[test]
    fn configurable_memory_limit_rejects_processor_instantiation() {
        let mut def = definition("tools/call");
        def.processor.path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pass.wat");
        let prepared = prepare(&EvaluatorState::new(), vec![def])
            .expect("valid evaluator")
            .with_limits(SimulationLimits {
                fuel: 10_000,
                memory_bytes: 0,
                timeout_ms: 1000,
            });
        let arguments = HashMap::new();
        let result = prepared.evaluate(
            &SimulationInput {
                method: "tools/call",
                namespace: "default",
                target: Some("tool"),
                arguments: &arguments,
            },
            &RuntimeRegistry::new(),
        );
        assert_eq!(result.reason_code(), "evaluator_processor_failed");
    }

    #[test]
    fn wall_budget_stops_loop_even_with_unlimited_fuel() {
        let prepared = prepare(&EvaluatorState::new(), vec![definition("tools/call")])
            .expect("valid evaluator")
            .with_limits(SimulationLimits {
                fuel: u64::MAX,
                memory_bytes: 64 * 1024 * 1024,
                timeout_ms: 10,
            });
        let arguments = HashMap::new();
        let start = std::time::Instant::now();
        let result = prepared.evaluate(
            &SimulationInput {
                method: "tools/call",
                namespace: "default",
                target: Some("tool"),
                arguments: &arguments,
            },
            &RuntimeRegistry::new(),
        );
        assert_eq!(result.reason_code(), "evaluator_processor_failed");
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
    }

    fn timed_loop(prepared: &PreparedEvaluators, timeout_ms: u64) -> std::time::Duration {
        let arguments = HashMap::new();
        let start = std::time::Instant::now();
        let result = prepared.evaluate_with_limits(
            &SimulationInput {
                method: "tools/call",
                namespace: "default",
                target: Some("tool"),
                arguments: &arguments,
            },
            &RuntimeRegistry::new(),
            SimulationLimits {
                fuel: u64::MAX,
                memory_bytes: 64 * 1024 * 1024,
                timeout_ms,
            },
        );
        assert_eq!(result.reason_code(), "evaluator_processor_failed");
        start.elapsed()
    }

    #[test]
    fn shared_processor_concurrent_calls_keep_independent_wall_deadlines() {
        let prepared = prepare(&EvaluatorState::new(), vec![definition("tools/call")])
            .expect("valid evaluator");
        let barrier = std::sync::Barrier::new(2);
        let (short, long) = std::thread::scope(|scope| {
            let short = scope.spawn(|| {
                barrier.wait();
                timed_loop(&prepared, 30)
            });
            let long = scope.spawn(|| {
                barrier.wait();
                timed_loop(&prepared, 180)
            });
            (short.join().unwrap(), long.join().unwrap())
        });
        assert!(short >= std::time::Duration::from_millis(30));
        assert!(long >= std::time::Duration::from_millis(180));
        assert!(long < std::time::Duration::from_secs(5));
    }

    #[test]
    fn wasm_host_mutation_is_suppressed() {
        use wanaku_types::registry::ToolRegistry as _;
        let registry = RuntimeRegistry::new();
        let tool = serde_json::from_value(serde_json::json!({
            "name": "tool", "description": "test", "uri": "test://tool", "type": "mcp-forward",
            "input_schema": {}, "namespace": "default"
        }))
        .expect("tool");
        registry.register_tool(tool);
        let mut def = definition("tools/call");
        def.processor.path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/side-effects.wat");
        let prepared = prepare(&EvaluatorState::new(), vec![def]).expect("valid evaluator");
        let arguments = HashMap::new();
        let result = prepared.evaluate(
            &SimulationInput {
                method: "tools/call",
                namespace: "default",
                target: Some("tool"),
                arguments: &arguments,
            },
            &registry,
        );
        assert_eq!(result.reason_code(), "evaluator_simulated");
        assert!(result.outcome.side_effects_suppressed());
        assert_eq!(registry.tool_count(), 1);
        assert!(registry.get_tool("default", "tool").is_some());
    }

    #[test]
    fn active_compiled_processor_survives_file_replacement() {
        let state = EvaluatorState::new();
        let directory = tempfile::tempdir().expect("directory");
        let path = directory.path().join("processor.wat");
        std::fs::write(&path, include_str!("../tests/fixtures/pass.wat")).unwrap();
        let mut definition = definition("tools/call");
        definition.processor.path = path.clone();
        state
            .try_activate(
                vec![definition.clone()],
                crate::revision::RevisionOrigin::Api,
                None,
                None,
            )
            .expect("activate");
        std::fs::write(&path, "changed invalid component").unwrap();
        let prepared = prepare(&state, vec![definition]).expect("active processor reused");
        let arguments = HashMap::new();
        let result = prepared.evaluate(
            &SimulationInput {
                method: "tools/call",
                namespace: "default",
                target: Some("tool"),
                arguments: &arguments,
            },
            &RuntimeRegistry::new(),
        );
        assert_eq!(result.reason_code(), "evaluator_simulated");
        assert!(matches!(result.outcome.action(), Some(ActionResult::Pass)));
    }

    #[test]
    fn blocking_wasi_import_is_rejected_before_execution() {
        let file = tempfile::NamedTempFile::new().expect("file");
        let component = include_str!("../tests/fixtures/pass.wat").replacen(
            "(component",
            r#"(component (import "wasi:io/poll@0.2.6" (instance))"#,
            1,
        );
        std::fs::write(file.path(), component).unwrap();
        let mut definition = definition("tools/call");
        definition.processor.path = file.path().to_path_buf();
        let issues = prepare(&EvaluatorState::new(), vec![definition])
            .err()
            .expect("unsupported capability");
        assert!(
            issues
                .iter()
                .any(|issue| issue.reason_code == "evaluator_processor_capability_unsupported")
        );
    }

    #[test]
    fn candidate_schema_never_retrieves_external_reference() {
        assert!(
            CompiledSchema::compile_offline(&serde_json::json!({
                "$ref": "http://127.0.0.1:1/secret"
            }))
            .is_none()
        );
        assert!(
            CompiledSchema::compile_offline(&serde_json::json!({
                "$defs": {"flag": {"type": "boolean"}}, "$ref": "#/$defs/flag"
            }))
            .is_some()
        );
    }
}
