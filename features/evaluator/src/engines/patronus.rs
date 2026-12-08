use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ort::{session::Session, value::Tensor};
use serde::{Deserialize, Serialize};
use tokenizers::Tokenizer;
use tokio::sync::Semaphore;

use crate::evaluation::EvaluationError;
use crate::revision::RevisionError;

const MAX_BYTES: usize = 32 * 1024;
const MAX_TOKENS: usize = 2048;
const TIMEOUT: Duration = Duration::from_secs(2);
static INFERENCE_SLOTS: Semaphore = Semaphore::const_new(2);

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "kebab-case")]
pub enum PatronusModel {
    WolfDefender,
    TigerGuard,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct PatronusDef {
    pub model: PatronusModel,
    /// Directory containing the matching model.onnx and tokenizer.json.
    #[cfg_attr(feature = "openapi", schema(value_type = String))]
    pub model_dir: PathBuf,
    #[serde(default = "default_threshold")]
    #[cfg_attr(feature = "openapi", schema(default = 0.5, minimum = 0, maximum = 1))]
    pub threshold: f64,
}

const fn default_threshold() -> f64 {
    0.5
}

impl PatronusDef {
    pub(crate) fn validate(&self, name: &str) -> Result<(), RevisionError> {
        let error = if !(0.0..=1.0).contains(&self.threshold) {
            "Patronus threshold must be between 0 and 1"
        } else if self.model_dir.as_os_str().is_empty() {
            "Patronus model_dir must not be empty"
        } else {
            return Ok(());
        };
        Err(RevisionError::ValidationFailed(format!(
            "evaluator '{name}': {error}"
        )))
    }
}

pub(crate) struct PatronusRuntime {
    session: Mutex<Session>,
    tokenizer: Tokenizer,
}

impl PatronusRuntime {
    pub(crate) fn load(dir: &Path) -> Result<Self, String> {
        let mut tokenizer = Tokenizer::from_file(dir.join("tokenizer.json"))
            .map_err(|error| format!("failed to load Patronus tokenizer: {error}"))?;
        tokenizer
            .with_truncation(None)
            .map_err(|error| format!("failed to disable Patronus tokenizer truncation: {error}"))?;
        tokenizer.with_padding(None);
        let session = load_session(&dir.join("model.onnx"))?;
        Ok(Self {
            session: Mutex::new(session),
            tokenizer,
        })
    }

    pub(crate) async fn evaluate(
        self: Arc<Self>,
        definition: &PatronusDef,
        arguments: &serde_json::Value,
    ) -> Result<String, EvaluationError> {
        let text = arguments.to_string();
        if text.len() > MAX_BYTES {
            return Err(EvaluationError::Inference);
        }
        let permit = INFERENCE_SLOTS
            .try_acquire()
            .map_err(|_| EvaluationError::Inference)?;
        let PatronusDef {
            model, threshold, ..
        } = *definition;
        let job = tokio::task::spawn_blocking(move || {
            // A timed-out task retains this slot until native inference returns.
            let _permit = permit;
            self.infer(&text, model, threshold)
        });
        tokio::time::timeout(TIMEOUT, job)
            .await
            .map_err(|_| EvaluationError::Inference)?
            .map_err(|_| EvaluationError::Inference)?
    }

    fn infer(
        &self,
        text: &str,
        model: PatronusModel,
        threshold: f64,
    ) -> Result<String, EvaluationError> {
        let mut session = self
            .session
            .try_lock()
            .map_err(|_| EvaluationError::Inference)?;
        let tokens = self
            .tokenizer
            .encode(text, true)
            .map_err(|_| EvaluationError::Inference)?;
        let len = tokens.len();
        if !(1..=MAX_TOKENS).contains(&len) {
            return Err(EvaluationError::Inference);
        }
        let ids = input_tensor(tokens.get_ids())?;
        let mask = input_tensor(tokens.get_attention_mask())?;
        let outputs = session
            .run(ort::inputs!["input_ids" => ids, "attention_mask" => mask])
            .map_err(|_| EvaluationError::Inference)?;
        let (shape, logits) = outputs
            .get("logits")
            .ok_or(EvaluationError::Inference)?
            .try_extract_tensor::<f32>()
            .map_err(|_| EvaluationError::Inference)?;
        if **shape != [1, 2] {
            return Err(EvaluationError::Inference);
        }
        decision(model, threshold, logits)
    }
}

fn load_session(path: &Path) -> Result<Session, String> {
    let library = std::env::var_os("ORT_DYLIB_PATH")
        .filter(|path| !path.is_empty())
        .ok_or("set ORT_DYLIB_PATH to the ONNX Runtime shared library")?;
    ort::init_from(library)
        .map_err(|error| format!("failed to load ONNX Runtime: {error}"))?
        .commit();
    let session = Session::builder()
        .and_then(|builder| builder.with_intra_threads(1).map_err(Into::into))
        .and_then(|mut builder| builder.commit_from_file(path))
        .map_err(|error| format!("failed to load Patronus ONNX model: {error}"))?;
    let mut inputs = session
        .inputs()
        .iter()
        .map(ort::value::Outlet::name)
        .collect::<Vec<_>>();
    inputs.sort_unstable();
    if inputs != ["attention_mask", "input_ids"]
        || !session
            .outputs()
            .iter()
            .any(|output| output.name() == "logits")
    {
        return Err("Patronus model must expose input_ids, attention_mask, and logits".to_owned());
    }
    Ok(session)
}

fn input_tensor(values: &[u32]) -> Result<Tensor<i64>, EvaluationError> {
    let data: Vec<i64> = values.iter().copied().map(i64::from).collect();
    Tensor::from_array(([1, data.len()], data)).map_err(|_| EvaluationError::Inference)
}

fn decision(
    model: PatronusModel,
    threshold: f64,
    logits: &[f32],
) -> Result<String, EvaluationError> {
    let [negative, positive] = logits else {
        return Err(EvaluationError::Inference);
    };
    if !negative.is_finite() || !positive.is_finite() {
        return Err(EvaluationError::Inference);
    }
    let score = 1.0 / (1.0 + (f64::from(*negative) - f64::from(*positive)).exp());
    let flagged = score > threshold;
    let label = match (model, flagged) {
        (PatronusModel::WolfDefender, false) => "BENIGN",
        (PatronusModel::WolfDefender, true) => "INJECTION",
        (PatronusModel::TigerGuard, false) => "SAFE",
        (PatronusModel::TigerGuard, true) => "UNSAFE",
    };
    Ok(serde_json::json!({
        "allow": !flagged,
        "label": label,
        "score": score
    })
    .to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn class_order_and_strict_threshold() {
        for (model, clean, flagged) in [
            (PatronusModel::WolfDefender, "BENIGN", "INJECTION"),
            (PatronusModel::TigerGuard, "SAFE", "UNSAFE"),
        ] {
            for (logits, threshold, label, allow, score) in [
                ([0.0, 0.0], 0.5, clean, true, 0.5),
                ([2.0, 0.0], 0.5, clean, true, 0.119_202_922),
                ([0.0, 2.0], 0.5, flagged, false, 0.880_797_078),
                ([0.0, 2.0], 0.9, clean, true, 0.880_797_078),
            ] {
                let result: serde_json::Value =
                    serde_json::from_str(&decision(model, threshold, &logits).unwrap()).unwrap();
                assert_eq!(result["label"], label);
                assert_eq!(result["allow"], allow);
                assert!((result["score"].as_f64().unwrap() - score).abs() < 1e-9);
            }
        }
    }

    #[test]
    fn threshold_defaults_and_rejects_out_of_range_values() {
        let mut definition: PatronusDef =
            serde_yaml::from_str("model: wolf-defender\nmodel_dir: /models/wolf").unwrap();
        assert!((definition.threshold - 0.5).abs() < f64::EPSILON);
        assert!(definition.validate("test").is_ok());
        for threshold in [-0.01, 1.01, f64::NAN, f64::INFINITY] {
            definition.threshold = threshold;
            assert!(definition.validate("test").is_err());
        }
    }

    #[test]
    fn invalid_logits_fail_inference() {
        for logits in [&[0.0][..], &[0.0, f32::NAN], &[f32::INFINITY, 0.0]] {
            assert_eq!(
                decision(PatronusModel::WolfDefender, 0.5, logits),
                Err(EvaluationError::Inference)
            );
        }
    }
}
