#![cfg_attr(
    feature = "openapi",
    expect(
        clippy::large_stack_frames,
        reason = "Utoipa generates nested governance schema construction"
    )
)]

//! OpenAPI request and response types for evaluator management.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use wanaku_types::revision::RevisionMetadata;

use crate::config::{EvaluatorDef, PatronusModel};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct UpdateEvaluatorsRequest {
    #[serde(default)]
    pub evaluators: Vec<EvaluatorDef>,
    #[serde(default)]
    pub expected_revision: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ActivateRevisionRequest {
    #[serde(default)]
    pub expected_revision: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct EvaluatorRevisionResponse {
    pub revision: RevisionMetadata,
    pub evaluators: Vec<EvaluatorDef>,
}

/// Router directory containing the verified Patronus artifact pair.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PatronusInstallResponse {
    pub model_dir: String,
}

/// Step of a Patronus installation. The router verifies each file after its download.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum PatronusInstallStage {
    Idle,
    DownloadingModel,
    DownloadingTokenizer,
    Verifying,
    Succeeded,
    Failed,
}

/// Progress of the current or most recent Patronus installation on this router.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PatronusInstallProgress {
    /// Model of the installation. Absent when the stage is `idle`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<PatronusModel>,
    pub stage: PatronusInstallStage,
    /// Bytes downloaded for the model and the tokenizer together. Stays 0 when
    /// the router only verifies installed files.
    pub downloaded_bytes: u64,
    /// Size of the model and the tokenizer together.
    pub total_bytes: u64,
    /// Verified model directory. Present only when the stage is `succeeded`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_dir: Option<String>,
}

/// Current router-side Patronus download policy.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct PatronusDownloads {
    pub enabled: bool,
}

pub type NamespaceBindings = HashMap<String, String>;

/// Runtime readiness of the active evaluator configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "lowercase")]
pub enum EvaluatorReadiness {
    Ready,
    Degraded,
    Invalid,
    Unconfigured,
    Disabled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct EvaluatorStatus {
    pub namespace: String,
    pub state: EvaluatorReadiness,
    pub reason_code: String,
    pub revision_id: Option<u64>,
    pub posture: wanaku_types::governance::GovernancePosture,
}
