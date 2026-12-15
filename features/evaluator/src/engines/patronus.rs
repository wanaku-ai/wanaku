use std::path::PathBuf;

use serde::{Deserialize, Serialize};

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
    #[serde(default = "default_threshold")]
    #[cfg_attr(feature = "openapi", schema(default = 0.5, minimum = 0, maximum = 1))]
    pub threshold: f64,
}

const fn default_threshold() -> f64 {
    0.5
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
