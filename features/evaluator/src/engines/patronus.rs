use std::path::PathBuf;

use serde::{Deserialize, Deserializer, Serialize};

use crate::revision::RevisionError;

#[cfg(feature = "patronus")]
mod runtime;
#[cfg(feature = "patronus")]
pub(crate) use runtime::{PatronusRuntime, install};

const UNAVAILABLE: &str = "this build does not include Patronus support (Cargo feature 'patronus')";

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
    #[serde(
        default = "default_threshold",
        deserialize_with = "deserialize_threshold"
    )]
    #[cfg_attr(feature = "openapi", schema(default = 0.5, minimum = 0, maximum = 1))]
    pub threshold: f64,
}

const fn default_threshold() -> f64 {
    0.5
}

// With serde_json's `arbitrary_precision`, a decimal inside an internally tagged
// enum such as `EvaluationEngine` reaches an `f64` field as a map, and parsing
// fails. `serde_json::Number` accepts that form and every other number spelling.
fn deserialize_threshold<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
    serde_json::Number::deserialize(deserializer)?
        .as_f64()
        .ok_or_else(|| serde::de::Error::custom("Patronus threshold must be a finite number"))
}

impl PatronusDef {
    pub(crate) fn validate(&self, name: &str) -> Result<(), RevisionError> {
        let error = if cfg!(not(feature = "patronus")) {
            UNAVAILABLE
        } else if !(0.0..=1.0).contains(&self.threshold) {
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

/// Stands in for the ONNX runtime when the `patronus` feature is off. It has
/// no values: loading always fails, so every Patronus evaluation fails closed.
#[cfg(not(feature = "patronus"))]
pub(crate) enum PatronusRuntime {}

#[cfg(not(feature = "patronus"))]
impl PatronusRuntime {
    pub(crate) fn load(_def: &PatronusDef) -> Result<Self, String> {
        Err(UNAVAILABLE.to_owned())
    }

    pub(crate) const fn model(&self) -> PatronusModel {
        match *self {}
    }

    pub(crate) async fn evaluate(
        self: std::sync::Arc<Self>,
        _threshold: f64,
        _arguments: &serde_json::Value,
    ) -> Result<String, crate::evaluation::EvaluationError> {
        match *self {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::EvaluationEngine;

    fn threshold(engine: &EvaluationEngine) -> Option<f64> {
        match engine {
            EvaluationEngine::Patronus(definition) => Some(definition.threshold),
            _ => None,
        }
    }

    #[test]
    fn threshold_parses_every_number_spelling_inside_the_tagged_engine() {
        for (spelling, expected) in [("0.7", 0.7), ("0.70", 0.7), ("7e-1", 0.7), ("1", 1.0)] {
            let json = format!(
                r#"{{"type":"patronus","model":"wolf-defender","model_dir":"/models/wolf","threshold":{spelling}}}"#
            );
            let engine: EvaluationEngine = serde_json::from_str(&json).unwrap();
            assert!(threshold(&engine).is_some_and(|t| (t - expected).abs() < f64::EPSILON));

            // A persisted engine must parse again.
            let saved = serde_json::to_string(&engine).unwrap();
            let reloaded: EvaluationEngine = serde_json::from_str(&saved).unwrap();
            assert!(threshold(&reloaded).is_some_and(|t| (t - expected).abs() < f64::EPSILON));
        }

        // Startup YAML also goes through the tagged engine.
        let yaml: EvaluationEngine = serde_yaml::from_str(
            "type: patronus\nmodel: wolf-defender\nmodel_dir: /models/wolf\nthreshold: 0.7",
        )
        .unwrap();
        assert!(threshold(&yaml).is_some_and(|t| (t - 0.7).abs() < f64::EPSILON));

        for (invalid, message) in [
            ("\"0.7\"", "expected a JSON number"),
            ("1e400", "Patronus threshold must be a finite number"),
        ] {
            let json = format!(
                r#"{{"type":"patronus","model":"wolf-defender","model_dir":"/models/wolf","threshold":{invalid}}}"#
            );
            let error = serde_json::from_str::<EvaluationEngine>(&json)
                .unwrap_err()
                .to_string();
            assert!(error.contains(message), "{invalid}: {error}");
        }
    }

    #[cfg(feature = "patronus")]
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

    #[cfg(not(feature = "patronus"))]
    #[test]
    fn build_without_patronus_rejects_configuration() {
        let definition: PatronusDef =
            serde_yaml::from_str("model: wolf-defender\nmodel_dir: /models/wolf").unwrap();
        let error = definition.validate("guard").unwrap_err().to_string();
        assert!(
            error.contains("evaluator 'guard': this build does not include Patronus support"),
            "{error}"
        );
        assert!(PatronusRuntime::load(&definition).is_err());
    }
}
