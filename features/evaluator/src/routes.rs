use http::{Response, StatusCode};
use tracing::info;
use wanaku_types::http_response::{json_err, json_ok};

use crate::config::EvaluatorsConfig;
#[cfg(feature = "patronus")]
use crate::config::PatronusModel;
use crate::revision::{RevisionError, RevisionOrigin};
use crate::state::EvaluatorState;

static ACTIVATION_SLOT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

type ParseResult<T> = Result<T, Box<Response<Vec<u8>>>>;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum EvaluatorRoute {
    #[cfg(feature = "patronus")]
    Patronus(PatronusRoute),
    ListEvaluators,
    Status,
    UpdateEvaluators,
    ListLlmConnections,
    ListRevisions,
    ActiveRevision,
    GetRevision(u64),
    ActivateRevision(u64),
    NotFound,
}

#[cfg(feature = "patronus")]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PatronusRoute {
    InstallModel(PatronusModel),
    InstallProgress,
    GetDownloads,
    UpdateDownloads,
}

pub(crate) fn resolve_evaluator_route(method: &str, path: &str) -> EvaluatorRoute {
    let Some(suffix) = path.strip_prefix("/api/v1/evaluators") else {
        return EvaluatorRoute::NotFound;
    };

    if suffix.is_empty() || suffix == "/" {
        return match method {
            "GET" => EvaluatorRoute::ListEvaluators,
            "PUT" => EvaluatorRoute::UpdateEvaluators,
            _ => EvaluatorRoute::NotFound,
        };
    }

    if matches!(suffix, "/status" | "/status/") {
        return if method == "GET" {
            EvaluatorRoute::Status
        } else {
            EvaluatorRoute::NotFound
        };
    }

    #[cfg(feature = "patronus")]
    if let Some(route) = resolve_patronus_route(method, suffix) {
        return EvaluatorRoute::Patronus(route);
    }

    if let Some(rev_suffix) = suffix.strip_prefix("/revisions") {
        return resolve_revision_route(method, rev_suffix);
    }

    match suffix.strip_prefix("/llm-connections") {
        Some(conn_suffix) => resolve_llm_connections_route(method, conn_suffix),
        None => EvaluatorRoute::NotFound,
    }
}

#[cfg(feature = "patronus")]
fn resolve_patronus_route(method: &str, suffix: &str) -> Option<PatronusRoute> {
    match (method, suffix) {
        ("GET", "/patronus/downloads") => return Some(PatronusRoute::GetDownloads),
        ("PUT", "/patronus/downloads") => return Some(PatronusRoute::UpdateDownloads),
        ("GET", "/patronus/install") => return Some(PatronusRoute::InstallProgress),
        ("POST", _) => {}
        _ => return None,
    }

    let model = match suffix
        .strip_prefix("/patronus/models/")?
        .strip_suffix("/install")?
    {
        "wolf-defender" => PatronusModel::WolfDefender,
        "tiger-guard" => PatronusModel::TigerGuard,
        _ => return None,
    };
    Some(PatronusRoute::InstallModel(model))
}

fn resolve_llm_connections_route(method: &str, suffix: &str) -> EvaluatorRoute {
    if !suffix.is_empty() && suffix != "/" {
        return EvaluatorRoute::NotFound;
    }
    match method {
        "GET" => EvaluatorRoute::ListLlmConnections,
        _ => EvaluatorRoute::NotFound,
    }
}

fn resolve_revision_route(method: &str, suffix: &str) -> EvaluatorRoute {
    if suffix.is_empty() || suffix == "/" {
        return match method {
            "GET" => EvaluatorRoute::ListRevisions,
            _ => EvaluatorRoute::NotFound,
        };
    }

    let Some(segment) = suffix.strip_prefix('/') else {
        return EvaluatorRoute::NotFound;
    };

    if segment == "active" && method == "GET" {
        return EvaluatorRoute::ActiveRevision;
    }

    // Check for /revisions/{id} and /revisions/{id}/activate.
    let (id_str, action) = match segment.split_once('/') {
        Some((id, rest)) => (id, Some(rest)),
        None => (segment, None),
    };

    let Ok(id) = id_str.parse::<u64>() else {
        return EvaluatorRoute::NotFound;
    };

    match (method, action) {
        ("GET", None) => EvaluatorRoute::GetRevision(id),
        ("POST", Some("activate")) => EvaluatorRoute::ActivateRevision(id),
        _ => EvaluatorRoute::NotFound,
    }
}

pub(crate) fn handle_status(
    state: &EvaluatorState,
    governance: &wanaku_types::governance::GovernanceConfig,
    query: Option<&str>,
) -> Response<Vec<u8>> {
    let namespace = form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .find(|(key, _)| key == "namespace")
        .map_or_else(|| "default".to_owned(), |(_, value)| value.into_owned());
    let posture = governance.resolve(&namespace);
    json_ok(&serde_json::json!(
        state.active_config().status(&namespace, posture)
    ))
}

pub(crate) fn handle_list_evaluators(state: &EvaluatorState) -> Response<Vec<u8>> {
    json_ok(&serde_json::json!(state.list_evaluators()))
}

/// Secret-free connection summaries only — never returns `api_key`.
pub(crate) fn handle_list_llm_connections(state: &EvaluatorState) -> Response<Vec<u8>> {
    json_ok(&serde_json::json!(state.list_llm_connections()))
}

/// Request body for the update evaluators endpoint. Optionally includes
/// an expected revision for optimistic concurrency control.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateEvaluatorsRequest {
    #[serde(default)]
    evaluators: Vec<crate::config::EvaluatorDef>,
    /// When set, the update is rejected with 409 Conflict if the current
    /// active revision does not match this value.
    #[serde(default)]
    expected_revision: Option<u64>,
}

pub(crate) async fn handle_update_evaluators(
    state: &EvaluatorState,
    body: &str,
) -> Response<Vec<u8>> {
    let (evaluators, expected_revision) = match parse_update_request(body) {
        Ok(parsed) => parsed,
        Err(resp) => return *resp,
    };

    let count = evaluators.len();
    info!(
        count = count,
        "evaluators update requested via management API"
    );

    let state = state.clone();
    run_activation(move || {
        state.try_activate(evaluators, RevisionOrigin::Api, None, expected_revision)
    })
    .await
}

pub(crate) fn handle_list_revisions(state: &EvaluatorState) -> Response<Vec<u8>> {
    let revisions = state.revision_store().list_revisions();
    json_ok(&serde_json::json!(revisions))
}

pub(crate) fn handle_active_revision(state: &EvaluatorState) -> Response<Vec<u8>> {
    match state.revision_store().active_revision() {
        Some(rev) => json_ok(&serde_json::json!({
            "revision": rev.metadata,
            "evaluators": rev.evaluators,
        })),
        None => json_err(StatusCode::NOT_FOUND, "no active revision"),
    }
}

pub(crate) fn handle_get_revision(state: &EvaluatorState, id: u64) -> Response<Vec<u8>> {
    match state.revision_store().get_revision(id) {
        Some(rev) => json_ok(&serde_json::json!({
            "revision": rev.metadata,
            "evaluators": rev.evaluators,
        })),
        None => json_err(StatusCode::NOT_FOUND, &format!("revision {id} not found")),
    }
}

pub(crate) async fn handle_activate_revision(
    state: &EvaluatorState,
    source_id: u64,
    body: &str,
) -> Response<Vec<u8>> {
    let expected_revision = match parse_activate_request(body) {
        Ok(rev) => rev,
        Err(resp) => return *resp,
    };

    let state = state.clone();
    run_activation(move || state.rollback(source_id, expected_revision)).await
}

async fn run_activation(
    activate: impl FnOnce() -> Result<crate::revision::Revision, RevisionError> + Send + 'static,
) -> Response<Vec<u8>> {
    let unavailable = || {
        json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "evaluator activation unavailable",
        )
    };
    let Ok(permit) = ACTIVATION_SLOT.acquire().await else {
        return unavailable();
    };
    match tokio::task::spawn_blocking(move || {
        // Keep admission occupied even if the HTTP request is cancelled.
        let _permit = permit;
        activate()
    })
    .await
    {
        Ok(Ok(revision)) => revision_ok_response(&revision),
        Ok(Err(error)) => revision_error_response(error),
        Err(error) => {
            tracing::error!(%error, "evaluator activation worker failed");
            unavailable()
        }
    }
}

fn parse_update_request(
    body: &str,
) -> ParseResult<(Vec<crate::config::EvaluatorDef>, Option<u64>)> {
    if let Ok(req) = serde_json::from_str::<UpdateEvaluatorsRequest>(body) {
        return Ok((req.evaluators, req.expected_revision));
    }
    match serde_json::from_str::<EvaluatorsConfig>(body) {
        Ok(config) => Ok((config.evaluators, None)),
        Err(e) => Err(Box::new(json_err(
            StatusCode::BAD_REQUEST,
            &format!("invalid evaluators config: {e}"),
        ))),
    }
}

fn parse_activate_request(body: &str) -> ParseResult<Option<u64>> {
    #[derive(serde::Deserialize, Default)]
    struct ActivateRequest {
        #[serde(default)]
        expected_revision: Option<u64>,
    }

    if body.is_empty() {
        return Ok(None);
    }
    match serde_json::from_str::<ActivateRequest>(body) {
        Ok(r) => Ok(r.expected_revision),
        Err(e) => Err(Box::new(json_err(
            StatusCode::BAD_REQUEST,
            &format!("invalid activate request: {e}"),
        ))),
    }
}

fn revision_ok_response(revision: &crate::revision::Revision) -> Response<Vec<u8>> {
    json_ok(&serde_json::json!({
        "revision": revision.metadata,
        "evaluators": revision.evaluators,
    }))
}

fn revision_error_response(err: RevisionError) -> Response<Vec<u8>> {
    match err {
        RevisionError::NotFound(id) => {
            json_err(StatusCode::NOT_FOUND, &format!("revision {id} not found"))
        }
        RevisionError::Conflict { expected, actual } => json_err(
            StatusCode::CONFLICT,
            &format!("expected active revision {expected}, but current is {actual}"),
        ),
        RevisionError::Persistence => json_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "revision storage unavailable",
        ),
        RevisionError::ValidationFailed(reason) => json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            &format!("configuration rejected: {reason}"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn misspelled_update_does_not_clear_configuration() {
        let state = EvaluatorState::new();
        let response = handle_update_evaluators(&state, r#"{"evalutors": []}"#).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(state.revision_store().active_revision_id().is_none());
    }

    #[test]
    fn update_request_accepts_patronus_threshold() {
        let body = r#"{"expected_revision":3,"evaluators":[{"name":"guard",
            "trigger":{"method":"tools/call"},
            "engine":{"type":"patronus","model":"wolf-defender","model_dir":"/models/wolf","threshold":0.70},
            "processor":{"path":"guard.wasm"}}]}"#;
        let parsed = parse_update_request(body);
        assert!(parsed.is_ok_and(|(evaluators, expected_revision)| {
            expected_revision == Some(3)
                && matches!(&evaluators[..], [evaluator] if matches!(
                    &evaluator.engine,
                    crate::config::EvaluationEngine::Patronus(definition)
                        if (definition.threshold - 0.7).abs() < f64::EPSILON
                ))
        }));
    }

    #[tokio::test]
    async fn cancelled_response_keeps_activation_permit_until_worker_finishes() {
        let (started, running) = tokio::sync::oneshot::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let request = tokio::spawn(run_activation(move || {
            started.send(()).ok();
            blocked.recv().ok();
            Err(RevisionError::ValidationFailed("test".into()))
        }));
        running.await.unwrap();
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        assert_eq!(ACTIVATION_SLOT.available_permits(), 0);
        release.send(()).unwrap();

        let response = run_activation(|| Err(RevisionError::NotFound(123))).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[cfg(feature = "patronus")]
    #[test]
    fn patronus_install_route_accepts_only_supported_models_and_post() {
        let prefix = "/api/v1/evaluators/patronus/models";
        for (name, model) in [
            ("wolf-defender", PatronusModel::WolfDefender),
            ("tiger-guard", PatronusModel::TigerGuard),
        ] {
            let path = format!("{prefix}/{name}/install");
            assert_eq!(
                resolve("POST", &path),
                EvaluatorRoute::Patronus(PatronusRoute::InstallModel(model))
            );
            assert_eq!(resolve("GET", &path), EvaluatorRoute::NotFound);
        }
        assert_eq!(
            resolve("POST", &format!("{prefix}/unknown/install")),
            EvaluatorRoute::NotFound
        );

        let progress = "/api/v1/evaluators/patronus/install";
        assert_eq!(
            resolve("GET", progress),
            EvaluatorRoute::Patronus(PatronusRoute::InstallProgress)
        );
        assert_eq!(resolve("POST", progress), EvaluatorRoute::NotFound);
    }

    fn resolve(method: &str, path: &str) -> EvaluatorRoute {
        resolve_evaluator_route(method, path)
    }

    #[test]
    fn status_route_and_namespace_posture() {
        use wanaku_types::governance::{
            EnforcementMode, GovernanceConfig, GovernancePostureOverride,
        };
        assert_eq!(
            resolve("GET", "/api/v1/evaluators/status"),
            EvaluatorRoute::Status
        );
        assert_eq!(
            resolve("PUT", "/api/v1/evaluators/status"),
            EvaluatorRoute::NotFound
        );
        let mut governance = GovernanceConfig::default();
        governance.namespaces.insert(
            "finance team".to_owned(),
            GovernancePostureOverride {
                mode: Some(EnforcementMode::Disabled),
                disabled_reason: Some("maintenance".to_owned()),
                ..GovernancePostureOverride::default()
            },
        );
        let response = handle_status(
            &EvaluatorState::new(),
            &governance,
            Some("namespace=finance%20team"),
        );
        let body: serde_json::Value = serde_json::from_slice(response.body()).unwrap();
        assert_eq!(body["data"]["state"], "disabled");
        assert_eq!(body["data"]["posture"]["disabled_reason"], "maintenance");
    }

    #[test]
    fn unknown_prefix_is_not_found() {
        assert_eq!(resolve("GET", "/api/v1/other"), EvaluatorRoute::NotFound);
        assert_eq!(resolve("GET", "/"), EvaluatorRoute::NotFound);
    }

    #[test]
    fn list_and_update_evaluators() {
        assert_eq!(
            resolve("GET", "/api/v1/evaluators"),
            EvaluatorRoute::ListEvaluators
        );
        assert_eq!(
            resolve("GET", "/api/v1/evaluators/"),
            EvaluatorRoute::ListEvaluators
        );
        assert_eq!(
            resolve("PUT", "/api/v1/evaluators"),
            EvaluatorRoute::UpdateEvaluators
        );
        assert_eq!(
            resolve("DELETE", "/api/v1/evaluators"),
            EvaluatorRoute::NotFound
        );
    }

    #[test]
    fn llm_connections_route() {
        assert_eq!(
            resolve("GET", "/api/v1/evaluators/llm-connections"),
            EvaluatorRoute::ListLlmConnections
        );
        assert_eq!(
            resolve("GET", "/api/v1/evaluators/llm-connections/"),
            EvaluatorRoute::ListLlmConnections
        );
        assert_eq!(
            resolve("PUT", "/api/v1/evaluators/llm-connections"),
            EvaluatorRoute::NotFound
        );
        assert_eq!(
            resolve("GET", "/api/v1/evaluators/llm-connections/extra"),
            EvaluatorRoute::NotFound
        );
    }

    #[test]
    fn removed_namespace_binding_routes_are_not_found() {
        for (method, path) in [
            ("GET", "/api/v1/evaluators/namespaces"),
            ("PUT", "/api/v1/evaluators/namespaces/prod"),
            ("DELETE", "/api/v1/evaluators/namespaces/prod"),
        ] {
            assert_eq!(resolve(method, path), EvaluatorRoute::NotFound);
        }
    }

    #[test]
    fn revision_list_and_active() {
        assert_eq!(
            resolve("GET", "/api/v1/evaluators/revisions"),
            EvaluatorRoute::ListRevisions
        );
        assert_eq!(
            resolve("GET", "/api/v1/evaluators/revisions/"),
            EvaluatorRoute::ListRevisions
        );
        assert_eq!(
            resolve("GET", "/api/v1/evaluators/revisions/active"),
            EvaluatorRoute::ActiveRevision
        );
    }

    #[test]
    fn revision_get_and_activate_by_id() {
        assert_eq!(
            resolve("GET", "/api/v1/evaluators/revisions/42"),
            EvaluatorRoute::GetRevision(42)
        );
        assert_eq!(
            resolve("POST", "/api/v1/evaluators/revisions/42/activate"),
            EvaluatorRoute::ActivateRevision(42)
        );
    }

    #[test]
    fn revision_invalid_id_is_not_found() {
        assert_eq!(
            resolve("GET", "/api/v1/evaluators/revisions/not-a-number"),
            EvaluatorRoute::NotFound
        );
        assert_eq!(
            resolve("POST", "/api/v1/evaluators/revisions/42/unknown"),
            EvaluatorRoute::NotFound
        );
        assert_eq!(
            resolve("PUT", "/api/v1/evaluators/revisions/42"),
            EvaluatorRoute::NotFound
        );
    }

    #[test]
    fn revision_prefix_requires_path_separator() {
        assert_eq!(
            resolve("GET", "/api/v1/evaluators/revisionsactive"),
            EvaluatorRoute::NotFound
        );
        assert_eq!(
            resolve("GET", "/api/v1/evaluators/revisions42"),
            EvaluatorRoute::NotFound
        );
    }
}
