#![deny(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod action;
pub mod api;
pub mod config;
pub mod engine;
pub mod engines;
pub mod evaluation;
pub mod filter;
mod host;
pub mod outcome;
pub use host::types as wit_types;
pub mod revision;
pub mod revision_persistence;
mod routes;
pub mod runner;
pub mod schema;
pub mod scope;
pub mod simulation;
pub mod state;

use http::Response;
use praxis_filter::{FilterRegistry, PipelineExtension, RequestExtensions};

use wanaku_types::feature::{Feature, HttpContext};

use crate::config::EvaluatorsConfig;
#[cfg(feature = "patronus")]
use crate::engines::patronus::install as patronus_install;
#[cfg(feature = "patronus")]
use crate::routes::PatronusRoute;
use crate::routes::{
    EvaluatorRoute, handle_activate_revision, handle_active_revision, handle_get_revision,
    handle_list_evaluators, handle_list_llm_connections, handle_list_revisions, handle_status,
    handle_update_evaluators, resolve_evaluator_route,
};
use crate::state::EvaluatorState;

pub struct EvaluatorFeature {
    state: EvaluatorState,
    audit: Option<wanaku_types::audit::AuditHandle>,
    governance: wanaku_types::governance::GovernanceConfig,
    #[cfg(feature = "patronus")]
    patronus_downloads: std::sync::atomic::AtomicBool,
    startup_deny: std::sync::atomic::AtomicBool,
}

impl EvaluatorFeature {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: EvaluatorState::new()
                .with_processor_runner(crate::runner::ProcessorRunner::from_env()),
            audit: None,
            governance: wanaku_types::governance::GovernanceConfig::default(),
            #[cfg(feature = "patronus")]
            patronus_downloads: std::sync::atomic::AtomicBool::new(
                std::env::var_os("WANAKU_PATRONUS_DOWNLOADS_ENABLED")
                    .is_none_or(|value| value == "true"),
            ),
            startup_deny: std::sync::atomic::AtomicBool::new(false),
        }
    }

    #[must_use]
    pub fn with_governance(mut self, config: wanaku_types::governance::GovernanceConfig) -> Self {
        self.governance = config;
        self
    }

    #[must_use]
    pub fn with_metrics(mut self, store: wanaku_infra::metrics::MetricsStore) -> Self {
        self.state = self.state.with_metrics(store);
        self
    }

    #[must_use]
    pub fn with_audit(mut self, store: wanaku_types::audit::AuditHandle) -> Self {
        self.audit = Some(store);
        self
    }

    /// Enable revision persistence, loading any previously persisted history and
    /// restoring the active revision as the live runtime configuration. Call
    /// after [`Self::with_metrics`] so the restored snapshot updates metrics.
    #[must_use]
    pub fn with_revision_persistence(
        mut self,
        backend: std::sync::Arc<dyn crate::revision_persistence::RevisionPersistence>,
    ) -> Self {
        self.state = self.state.with_revision_persistence(backend);
        self
    }

    #[must_use]
    pub fn state(&self) -> EvaluatorState {
        self.state.clone()
    }

    fn load_startup_policy(&self, root: &serde_yaml::Value) -> bool {
        let deny = match root.get("evaluator_startup_failure") {
            None => false,
            Some(value) => match value.as_str() {
                Some("abort") => false,
                Some("deny") => true,
                _ => {
                    self.state.mark_invalid("startup_policy_invalid");
                    return false;
                }
            },
        };
        self.startup_deny
            .store(deny, std::sync::atomic::Ordering::Relaxed);
        true
    }

    fn load_llm_connections_from_yaml(&self, root: &serde_yaml::Value) {
        let Some(conn_val) = root.get("llm_connections") else {
            return;
        };
        let Some(connections) = parse_llm_connections_yaml(conn_val) else {
            self.state.mark_invalid("connection_configuration_invalid");
            return;
        };

        if let Err(e) = self.state.load_llm_connections(connections) {
            self.state.mark_invalid("connection_configuration_invalid");
            tracing::error!(error = %e, "llm_connections rejected; no connections loaded");
        }
    }

    fn load_system_one_connections_from_yaml(&self, root: &serde_yaml::Value) {
        let Some(conn_val) = root.get("typesafe_system_one_connections") else {
            return;
        };
        let Some(connections) = parse_system_one_connections_yaml(conn_val) else {
            self.state.mark_invalid("connection_configuration_invalid");
            return;
        };
        if let Err(error) = self.state.load_system_one_connections(connections) {
            self.state.mark_invalid("connection_configuration_invalid");
            tracing::error!(error = %error, "typesafe_system_one_connections rejected; no connections loaded");
        }
    }

    fn load_opa_connections_from_yaml(&self, root: &serde_yaml::Value) {
        let Some(conn_val) = root.get("opa_connections") else {
            return;
        };
        let connections = match serde_yaml::from_value::<Vec<crate::config::OpaConnection>>(
            conn_val.clone(),
        ) {
            Ok(connections) => connections,
            Err(error) => {
                tracing::warn!(error = %error, "failed to parse opa_connections from wanaku.yaml");
                self.state.mark_invalid("connection_configuration_invalid");
                return;
            }
        };
        if let Err(error) = self.state.load_opa_connections(&connections) {
            self.state.mark_invalid("connection_configuration_invalid");
            tracing::error!(error = %error, "opa_connections rejected; no connections loaded");
        }
    }
}

impl Default for EvaluatorFeature {
    fn default() -> Self {
        Self::new()
    }
}

struct EvaluatorStateExtension {
    state: EvaluatorState,
}

impl PipelineExtension for EvaluatorStateExtension {
    fn prepare(&self, extensions: &mut RequestExtensions) {
        extensions.insert(self.state.clone());
    }
}

#[async_trait::async_trait]
impl Feature for EvaluatorFeature {
    fn name(&self) -> &'static str {
        "evaluator"
    }

    fn register_filters(&self, registry: &mut FilterRegistry) {
        praxis_filter::register_filters!(
            @register registry,
            http "wanaku_evaluator" => crate::filter::EvaluatorFilter::from_config
        );
    }

    fn pipeline_extensions(&self) -> Vec<Box<dyn PipelineExtension>> {
        vec![Box::new(EvaluatorStateExtension {
            state: self.state.clone(),
        })]
    }

    async fn handle_route(&self, ctx: &HttpContext<'_>) -> Option<Response<Vec<u8>>> {
        let route = resolve_evaluator_route(ctx.method, ctx.path);
        let administrative_operation = administrative_operation(&route);
        let response = match route {
            #[cfg(feature = "patronus")]
            EvaluatorRoute::Patronus(route) => {
                let body = ctx.body.unwrap_or("");
                patronus_install::dispatch(route, &self.patronus_downloads, body).await
            }
            EvaluatorRoute::Status => handle_status(&self.state, &self.governance, ctx.query),
            EvaluatorRoute::ListEvaluators => handle_list_evaluators(&self.state),
            EvaluatorRoute::UpdateEvaluators => {
                handle_update_evaluators(&self.state, ctx.body.unwrap_or("")).await
            }
            EvaluatorRoute::ListLlmConnections => handle_list_llm_connections(&self.state),
            EvaluatorRoute::ListRevisions => handle_list_revisions(&self.state),
            EvaluatorRoute::ActiveRevision => handle_active_revision(&self.state),
            EvaluatorRoute::GetRevision(id) => handle_get_revision(&self.state, id),
            EvaluatorRoute::ActivateRevision(id) => {
                handle_activate_revision(&self.state, id, ctx.body.unwrap_or("")).await
            }
            EvaluatorRoute::NotFound => return None,
        };
        if let Some(operation) = administrative_operation {
            record_administrative_event(self.audit.as_ref(), ctx, operation, response.status());
        }
        Some(response)
    }

    fn load_yaml_config(&self, root: &serde_yaml::Value) {
        // Connections are config-only and must load before reconciliation so
        // that activation can validate every evaluator's connection reference.
        self.load_llm_connections_from_yaml(root);
        self.load_system_one_connections_from_yaml(root);
        self.load_opa_connections_from_yaml(root);

        if !self.load_startup_policy(root) {
            return;
        }
        if self.state.active_config().invalid_reason.is_some() {
            return;
        }
        let startup_defs = match root.get("evaluators") {
            Some(value) => match parse_evaluator_yaml(value) {
                Some(defs) => Some(defs),
                None => {
                    self.state.mark_invalid("configuration_invalid");
                    return;
                }
            },
            None => None,
        };

        if let Some(ref defs) = startup_defs {
            tracing::info!(count = defs.len(), "evaluators loaded from wanaku.yaml");
        }

        // Reconcile the startup config against any persisted active revision.
        // Every path re-validates and re-compiles through the safe activation
        // path and fails closed, so a restart behaves like a first boot.
        self.state.reconcile_startup(startup_defs);
    }

    fn validate_startup(&self) -> Result<(), String> {
        let snapshot = self.state.try_active_config().map_err(str::to_owned)?;
        match snapshot.invalid_reason {
            Some(reason) if !self.startup_deny.load(std::sync::atomic::Ordering::Relaxed) => {
                Err(format!("evaluator startup failed: {reason}"))
            }
            _ => Ok(()),
        }
    }

    fn load_env_config(&self) {}
}

const fn administrative_operation(route: &EvaluatorRoute) -> Option<&'static str> {
    match route {
        #[cfg(feature = "patronus")]
        EvaluatorRoute::Patronus(PatronusRoute::UpdateDownloads) => {
            Some("evaluator.patronus.downloads.update")
        }
        #[cfg(feature = "patronus")]
        EvaluatorRoute::Patronus(PatronusRoute::InstallModel(_)) => {
            Some("evaluator.patronus.install")
        }
        EvaluatorRoute::UpdateEvaluators => Some("evaluator.update"),
        EvaluatorRoute::ActivateRevision(_) => Some("evaluator.revision.activate"),
        _ => None,
    }
}

fn record_administrative_event(
    store: Option<&wanaku_types::audit::AuditHandle>,
    ctx: &HttpContext<'_>,
    operation: &str,
    status: http::StatusCode,
) {
    use wanaku_types::audit::AuditStore as _;
    let Some(store) = store else {
        return;
    };
    store.record(administrative_event(ctx, operation, status));
}

fn administrative_event(
    ctx: &HttpContext<'_>,
    operation: &str,
    status: http::StatusCode,
) -> wanaku_types::audit::AuditEvent {
    use wanaku_types::audit::{AuditCategory, AuditEvent};
    let (decision, reason_code, explanation) = change_outcome(status.is_success());
    let mut event = AuditEvent::new(
        AuditCategory::Administrative,
        decision,
        operation,
        reason_code,
        explanation,
    );
    event.protocol = "http".to_owned();
    event.target_type = Some("evaluator_configuration".to_owned());
    event.target = Some(ctx.path.to_owned());
    event.response_status = Some(status.as_u16());
    if let Some(request_id) = ctx
        .headers
        .get("x-request-id")
        .and_then(|value| value.to_str().ok())
    {
        correlate(&mut event, request_id);
    }
    event
}

/// The audit decision, reason code and explanation of a configuration change.
const fn change_outcome(
    success: bool,
) -> (
    wanaku_types::audit::AuditDecision,
    &'static str,
    &'static str,
) {
    if success {
        (
            wanaku_types::audit::AuditDecision::Allow,
            "configuration_changed",
            "The governance configuration changed.",
        )
    } else {
        (
            wanaku_types::audit::AuditDecision::Error,
            "configuration_change_failed",
            "The governance configuration change failed.",
        )
    }
}

/// Uses the request ID as the request, correlation and stream ID of an event.
fn correlate(event: &mut wanaku_types::audit::AuditEvent, request_id: &str) {
    event.request_id = Some(request_id.to_owned());
    event.correlation_id = request_id.to_owned();
    event.stream_id = request_id.to_owned();
}

fn parse_llm_connections_yaml(
    conn_val: &serde_yaml::Value,
) -> Option<Vec<crate::config::LlmConnection>> {
    match serde_yaml::from_value::<Vec<crate::config::LlmConnection>>(conn_val.clone()) {
        Ok(connections) => Some(connections),
        Err(e) => {
            tracing::warn!(error = %e, "failed to parse llm_connections from wanaku.yaml");
            None
        }
    }
}

fn parse_system_one_connections_yaml(
    conn_val: &serde_yaml::Value,
) -> Option<Vec<crate::config::SystemOneConnection>> {
    match serde_yaml::from_value::<Vec<crate::config::SystemOneConnection>>(conn_val.clone()) {
        Ok(connections) => Some(connections),
        Err(error) => {
            tracing::warn!(error = %error, "failed to parse typesafe_system_one_connections from wanaku.yaml");
            None
        }
    }
}

fn parse_evaluator_yaml(eval_val: &serde_yaml::Value) -> Option<Vec<crate::config::EvaluatorDef>> {
    match serde_yaml::from_value::<EvaluatorsConfig>(eval_val.clone()) {
        Ok(config) => Some(config.evaluators),
        Err(e) => {
            match serde_yaml::from_value::<Vec<crate::config::EvaluatorDef>>(eval_val.clone()) {
                Ok(defs) => Some(defs),
                Err(_) => {
                    tracing::warn!(error = %e, "failed to parse evaluators config from wanaku.yaml");
                    None
                }
            }
        }
    }
}

#[cfg(test)]
mod audit_tests {
    use http::{HeaderMap, HeaderValue, StatusCode};
    use std::sync::Arc;
    use wanaku_infra::audit::InMemoryAuditStore;
    use wanaku_types::audit::{AuditHandle, AuditQuery, AuditStore as _};

    use super::record_administrative_event;

    #[test]
    fn malformed_connections_make_startup_invalid() {
        use wanaku_types::feature::Feature;
        for yaml in [
            "llm_connections: invalid",
            "typesafe_system_one_connections: invalid",
            "opa_connections: invalid",
            "opa_connections: [{name: opa, url: 'opa:8181'}]",
        ] {
            let feature = super::EvaluatorFeature::new();
            feature.load_yaml_config(&serde_yaml::from_str(yaml).unwrap());
            assert!(feature.validate_startup().is_err());
            assert_eq!(
                feature.state.active_config().invalid_reason,
                Some("connection_configuration_invalid")
            );
        }
    }

    #[test]
    fn non_string_startup_policy_is_invalid() {
        use wanaku_types::feature::Feature;
        let feature = super::EvaluatorFeature::new();
        feature.load_yaml_config(&serde_yaml::from_str("evaluator_startup_failure: true").unwrap());
        assert!(feature.validate_startup().is_err());
        assert_eq!(
            feature.state.active_config().invalid_reason,
            Some("startup_policy_invalid")
        );
    }

    #[test]
    fn malformed_startup_defaults_to_abort_and_can_explicitly_deny() {
        use wanaku_types::feature::Feature;
        let feature = super::EvaluatorFeature::new();
        feature.load_yaml_config(&serde_yaml::from_str("evaluators: {evalutors: []}").unwrap());
        assert!(feature.validate_startup().is_err());
        assert_eq!(
            feature.state.active_config().invalid_reason,
            Some("configuration_invalid")
        );
        let feature = super::EvaluatorFeature::new();
        feature.load_yaml_config(
            &serde_yaml::from_str("evaluators: invalid\nevaluator_startup_failure: deny").unwrap(),
        );
        assert!(feature.validate_startup().is_ok());
        assert_eq!(
            feature.state.active_config().invalid_reason,
            Some("configuration_invalid")
        );
    }

    #[test]
    fn administrative_events_use_request_correlation_header() {
        let store = AuditHandle::new(Arc::new(InMemoryAuditStore::new(10)));
        let mut headers = HeaderMap::new();
        headers.insert("x-request-id", HeaderValue::from_static("request-42"));
        let ctx = wanaku_types::feature::HttpContext::new(
            "PUT",
            "/api/v1/evaluators",
            None,
            None,
            &headers,
        );

        record_administrative_event(Some(&store), &ctx, "evaluator.update", StatusCode::OK);

        let events = store.query(&AuditQuery {
            limit: 10,
            ..AuditQuery::default()
        });
        assert_eq!(events.total, 1);
        assert_eq!(events.events[0].request_id.as_deref(), Some("request-42"));
        assert_eq!(events.events[0].correlation_id, "request-42");
        assert_eq!(events.events[0].stream_id, "request-42");
        assert!(events.events[0].actor.is_none());
    }
}

#[cfg(all(test, feature = "patronus"))]
mod patronus_download_tests {
    use super::EvaluatorFeature;
    use http::{HeaderMap, Response, StatusCode};
    use wanaku_types::feature::{Feature, HttpContext};

    const SETTINGS: &str = "/api/v1/evaluators/patronus/downloads";
    const PROGRESS: &str = "/api/v1/evaluators/patronus/install";
    const INSTALL: &str = "/api/v1/evaluators/patronus/models/wolf-defender/install";

    async fn request(
        feature: &EvaluatorFeature,
        method: &str,
        path: &str,
        body: Option<&str>,
    ) -> Response<Vec<u8>> {
        feature
            .handle_route(&HttpContext::new(
                method,
                path,
                None,
                body,
                &HeaderMap::new(),
            ))
            .await
            .unwrap()
    }

    fn assert_setting(response: &Response<Vec<u8>>, enabled: bool) {
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[http::header::CACHE_CONTROL], "no-store");
        let body: serde_json::Value = serde_json::from_slice(response.body()).unwrap();
        assert_eq!(body["data"]["enabled"], enabled);
    }

    #[tokio::test]
    async fn management_can_disable_and_enable_patronus_downloads() {
        let feature = EvaluatorFeature::new();
        assert_setting(
            &request(&feature, "PUT", SETTINGS, Some(r#"{"enabled":false}"#)).await,
            false,
        );
        let invalid = request(&feature, "PUT", SETTINGS, Some(r#"{"enabled":"true"}"#)).await;
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
        assert_setting(&request(&feature, "GET", SETTINGS, None).await, false);
        assert_eq!(
            request(&feature, "POST", INSTALL, None).await.status(),
            StatusCode::FORBIDDEN
        );

        assert_setting(
            &request(&feature, "PUT", SETTINGS, Some(r#"{"enabled":true}"#)).await,
            true,
        );
        assert_setting(&request(&feature, "GET", SETTINGS, None).await, true);
        assert!(feature.state().active_config().revision_id.is_none());
    }

    #[tokio::test]
    async fn management_reports_idle_install_progress() {
        let response = request(&EvaluatorFeature::new(), "GET", PROGRESS, None).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[http::header::CACHE_CONTROL], "no-store");
        let body: serde_json::Value = serde_json::from_slice(response.body()).unwrap();
        assert_eq!(
            body["data"],
            serde_json::json!({"stage": "idle", "downloaded_bytes": 0, "total_bytes": 0})
        );
    }
}

#[cfg(all(test, not(feature = "patronus")))]
mod patronus_unavailable_tests {
    use http::HeaderMap;
    use wanaku_types::feature::{Feature, HttpContext};

    #[tokio::test]
    async fn patronus_routes_are_absent() {
        let feature = super::EvaluatorFeature::new();
        let headers = HeaderMap::new();
        for (method, path, body) in [
            ("GET", "/api/v1/evaluators/patronus/downloads", None),
            ("GET", "/api/v1/evaluators/patronus/install", None),
            (
                "PUT",
                "/api/v1/evaluators/patronus/downloads",
                Some(r#"{"enabled":true}"#),
            ),
            (
                "POST",
                "/api/v1/evaluators/patronus/models/wolf-defender/install",
                None,
            ),
        ] {
            let ctx = HttpContext::new(method, path, None, body, &headers);
            assert!(
                feature.handle_route(&ctx).await.is_none(),
                "{method} {path}"
            );
        }
    }
}
