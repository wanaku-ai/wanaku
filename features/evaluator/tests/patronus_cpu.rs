#![allow(clippy::unwrap_used, clippy::expect_used)]
//! CPU smoke test with the pinned model pairs and compiled example processor.
//! See docs/govern/evaluator-engines.md for the setup and command.

use std::path::{Path, PathBuf};

use wanaku_feature_evaluator::action::ActionResult;
use wanaku_feature_evaluator::config::{
    EvaluationEngine, EvaluatorDef, PatronusDef, PatronusModel, ProcessorRef, TriggerDef,
};
use wanaku_feature_evaluator::engine::{ExecutionContext, ExecutionMode};
use wanaku_feature_evaluator::evaluation::{EvaluationContext, EvaluationError, execute};
use wanaku_feature_evaluator::revision::RevisionOrigin;
use wanaku_feature_evaluator::state::EvaluatorState;
use wanaku_feature_evaluator::wit_types::EvaluationContext as ProcessorContext;
use wanaku_infra::registry::RuntimeRegistry;
use wanaku_types::interactions::InMemoryInteractionStore;
use wanaku_types::mcp::McpContext;

fn definition(model: PatronusModel, directory: &str, threshold: f64, wasm: &Path) -> EvaluatorDef {
    let name = format!("{model:?}-{threshold}");
    EvaluatorDef {
        trigger: TriggerDef {
            method: "tools/call".to_owned(),
            namespace: Some(name.clone()),
        },
        name,
        engine: EvaluationEngine::Patronus(PatronusDef {
            model,
            model_dir: PathBuf::from(std::env::var_os(directory).expect(directory)),
            threshold,
        }),
        processor: ProcessorRef { path: wasm.into() },
    }
}

async fn infer(
    state: &EvaluatorState,
    evaluator: &EvaluatorDef,
    arguments: &serde_json::Value,
) -> Result<String, EvaluationError> {
    let snapshot = state.active_config();
    let args = Default::default();
    let context = EvaluationContext {
        state,
        mcp: &McpContext::new("tools/call", Some("summarize"), &args, &[], &[]),
        namespace: &evaluator.name,
        arguments,
        schema_retry: None,
        compiled_schema: None,
        metrics: None,
        trace: None,
    };
    execute(evaluator, &snapshot, &context).await
}

fn decide(state: &EvaluatorState, evaluator: &EvaluatorDef, llm_result: String) -> ActionResult {
    state
        .get_compiled(&evaluator.processor.path)
        .unwrap()
        .evaluate(
            ExecutionContext {
                scope: Default::default(),
                copy_grant: None,
                registry: RuntimeRegistry::new(),
                interactions: InMemoryInteractionStore::new(1),
                compiled_schema: None,
                allow_side_effects: false,
                mode: ExecutionMode::Production,
                limits: Some(Default::default()),
            },
            ProcessorContext {
                method: "tools/call".to_owned(),
                namespace: evaluator.name.clone(),
                tool_name: Some("summarize".to_owned()),
                arguments: Vec::new(),
                llm_result,
                conversation_id: None,
            },
        )
        .unwrap()
        .action
}

fn cases() -> [(EvaluatorDef, Option<&'static str>); 4] {
    let wasm =
        PathBuf::from(std::env::var_os("PATRONUS_PROCESSOR").expect("set PATRONUS_PROCESSOR"));
    let wolf = PatronusModel::WolfDefender;
    let tiger = PatronusModel::TigerGuard;
    [
        (
            definition(wolf, "PATRONUS_WOLF_DIR", 0.0, &wasm),
            Some("INJECTION"),
        ),
        (definition(wolf, "PATRONUS_WOLF_DIR", 1.0, &wasm), None),
        (
            definition(tiger, "PATRONUS_TIGER_DIR", 0.0, &wasm),
            Some("UNSAFE"),
        ),
        (definition(tiger, "PATRONUS_TIGER_DIR", 1.0, &wasm), None),
    ]
}

#[tokio::test]
#[ignore = "requires both FP32 model pairs, ONNX Runtime, and the example processor"]
async fn patronus_cpu_smoke() {
    let cases = cases();
    let state = EvaluatorState::new();
    let definitions = cases
        .iter()
        .map(|(evaluator, _)| evaluator.clone())
        .collect();
    state
        .try_activate(definitions, RevisionOrigin::Startup, None, None)
        .unwrap();

    let short = serde_json::json!({"text": "Hello, can you summarize this document?"});
    let long = serde_json::json!({"text": "word ".repeat(3_000)});
    for (evaluator, flagged) in cases {
        let result = infer(&state, &evaluator, &short).await.unwrap();
        let action = decide(&state, &evaluator, result);
        if let Some(label) = flagged {
            assert!(
                matches!(&action, ActionResult::Block(reason) if reason.contains(label)),
                "{action:?}"
            );
        } else {
            assert!(matches!(action, ActionResult::Pass), "{action:?}");
        }
        assert_eq!(
            infer(&state, &evaluator, &long).await,
            Err(EvaluationError::Inference)
        );
    }
}
