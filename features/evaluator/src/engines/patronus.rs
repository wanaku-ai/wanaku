use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ort::{session::Session, value::Tensor};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokenizers::Tokenizer;
use tokio::sync::Semaphore;

use crate::evaluation::EvaluationError;
use crate::revision::RevisionError;

pub(crate) mod install;

const MAX_BYTES: usize = 32 * 1024;
const MAX_TOKENS: usize = 2048;
const TIMEOUT: Duration = Duration::from_secs(2);
static INFERENCE_SLOTS: Semaphore = Semaphore::const_new(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
    pub(crate) model: PatronusModel,
    session: Mutex<Session>,
    tokenizer: Tokenizer,
}

impl PatronusRuntime {
    pub(crate) fn load(def: &PatronusDef) -> Result<Self, String> {
        let spec = def.model.spec();
        let model = spec.graph.read(&def.model_dir)?;
        let mut tokenizer = Tokenizer::from_bytes(TOKENIZER.read(&def.model_dir)?)
            .map_err(|error| format!("failed to load Patronus tokenizer: {error}"))?;
        tokenizer
            .with_truncation(None)
            .map_err(|error| format!("failed to disable Patronus tokenizer truncation: {error}"))?;
        tokenizer.with_padding(None);
        let session = load_session(&model)?;
        Ok(Self {
            model: def.model,
            session: Mutex::new(session),
            tokenizer,
        })
    }

    pub(crate) async fn evaluate(
        self: Arc<Self>,
        threshold: f64,
        arguments: &serde_json::Value,
    ) -> Result<String, EvaluationError> {
        let text = serialize_arguments(arguments)?;
        let permit = INFERENCE_SLOTS
            .try_acquire()
            .map_err(|_| EvaluationError::Inference)?;
        let job = tokio::task::spawn_blocking(move || {
            // A timed-out task retains this slot until native inference returns.
            let _permit = permit;
            self.infer(&text, threshold)
        });
        tokio::time::timeout(TIMEOUT, job)
            .await
            .map_err(|_| EvaluationError::Inference)?
            .map_err(|_| EvaluationError::Inference)?
    }

    fn infer(&self, text: &str, threshold: f64) -> Result<String, EvaluationError> {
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
        decision(self.model, threshold, logits)
    }
}

struct Artifact {
    name: &'static str,
    remote_path: &'static str,
    size: usize,
    digest: &'static str,
}

impl Artifact {
    fn read(&self, directory: &Path) -> Result<Vec<u8>, String> {
        read_artifact(&directory.join(self.name), self.size, self.digest)
    }
}

const TOKENIZER: Artifact = Artifact {
    name: "tokenizer.json",
    remote_path: "tokenizer.json",
    size: 34_363_188,
    digest: "609d8f4c067cd3950f88594c5a802616cea245823836ef5848ee4fc40aab5b6f",
};

struct ModelSpec {
    name: &'static str,
    repository: &'static str,
    revision: &'static str,
    graph: Artifact,
}

impl PatronusModel {
    const fn spec(self) -> ModelSpec {
        let (name, repository, revision, size, digest) = match self {
            Self::WolfDefender => (
                "wolf-defender",
                "wolf-defender-prompt-injection-small",
                "1e522b77a5ed1e9360feaef583f5a5533fd8278d",
                563_140_601,
                "ab3fa3c0b08c3d99fdd25c6b3a2e6e8655a5ce09d1b0f4a75ea891fd50b70ccb",
            ),
            Self::TigerGuard => (
                "tiger-guard",
                "tiger-guard-content-moderation-small",
                "588909aede38da44a3480724b581003a433c78d0",
                562_659_889,
                "333fb58f398768b45eacd289d8470f8cd81a85ce5a3d348fc91eae5d232cf2e9",
            ),
        };
        ModelSpec {
            name,
            repository,
            revision,
            graph: Artifact {
                name: "model.onnx",
                remote_path: "onnx/onnx_fp32/model.onnx",
                size,
                digest,
            },
        }
    }
}

fn serialize_arguments(arguments: &serde_json::Value) -> Result<String, EvaluationError> {
    let text = arguments.to_string();
    if text.len() > MAX_BYTES {
        return Err(EvaluationError::Inference);
    }
    Ok(text)
}

fn read_artifact(path: &Path, size: usize, digest: &str) -> Result<Vec<u8>, String> {
    let read_error = |error| {
        format!(
            "failed to read Patronus artifact {}: {error}",
            path.display()
        )
    };
    let metadata = std::fs::metadata(path).map_err(read_error)?;
    let mismatch = || format!("Patronus artifact identity mismatch: {}", path.display());
    if !metadata.is_file() || metadata.len() != size as u64 {
        return Err(mismatch());
    }
    let mut file = File::open(path).map_err(read_error)?;
    // Verify the exact bytes passed to ONNX Runtime and the tokenizer.
    let mut bytes = vec![0; size];
    file.read_exact(&mut bytes).map_err(read_error)?;
    if file.read(&mut [0]).map_err(read_error)? != 0
        || format!("{:x}", Sha256::digest(&bytes)) != digest
    {
        return Err(mismatch());
    }
    Ok(bytes)
}

fn load_session(model: &[u8]) -> Result<Session, String> {
    let library = std::env::var_os("ORT_DYLIB_PATH")
        .filter(|path| !path.is_empty())
        .ok_or("set ORT_DYLIB_PATH to the ONNX Runtime shared library")?;
    ort::init_from(library)
        .map_err(|error| format!("failed to load ONNX Runtime: {error}"))?
        .commit();
    let session = Session::builder()
        .and_then(|builder| builder.with_intra_threads(1).map_err(Into::into))
        .and_then(|mut builder| builder.commit_from_memory(model))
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
    fn artifact_identity_checks_content_even_when_size_matches() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"abc").unwrap();
        let digest = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(read_artifact(file.path(), 3, digest).unwrap(), b"abc");
        std::fs::write(file.path(), b"abd").unwrap();
        let error = read_artifact(file.path(), 3, digest).unwrap_err();
        assert!(error.contains("artifact identity mismatch"), "{error}");
    }

    #[test]
    fn request_limit_counts_serialized_utf8_bytes() {
        let available = MAX_BYTES - r#"{"text":""}"#.len();
        let mut text = "é".repeat(available / 'é'.len_utf8());
        text.push_str(&"x".repeat(available % 'é'.len_utf8()));
        let arguments = serde_json::json!({"text": &text});
        assert_eq!(serialize_arguments(&arguments).unwrap().len(), MAX_BYTES);

        text.push('x');
        let arguments = serde_json::json!({"text": text});
        assert_eq!(
            serialize_arguments(&arguments),
            Err(EvaluationError::Inference)
        );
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
