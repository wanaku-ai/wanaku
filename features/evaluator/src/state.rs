use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

use wanaku_infra::metrics::MetricsStore;

use crate::config::{
    EvaluationEngine, EvaluatorDef, LlmConnection, OpaConnection, PatronusDef, PatronusModel,
    SystemOneConnection,
};
use crate::engine::CompiledEvaluator;
use crate::engines::patronus::PatronusRuntime;
use crate::revision::{
    RecordRevisionParams, Revision, RevisionError, RevisionOrigin, RevisionStore,
};
use crate::runner::ProcessorRunner;
use crate::schema::CompiledSchema;

/// Immutable bundle of the runtime state derived from one evaluator
/// configuration: the evaluator definitions, compiled WASM modules, result
/// schemas, and local inference sessions.
///
/// These are replaced together as a single `Arc` swap so that readers
/// always observe a self-consistent configuration. A concurrent activation can
/// never expose evaluator definitions from one revision alongside compiled
/// modules or schemas from another.
///
/// A request captures one snapshot at its start via
/// [`EvaluatorState::active_config`] and resolves its evaluator definition,
/// result schema, engine session, and WASM processor from that same snapshot. This guarantees a
/// request never mixes artifacts from different revisions, even if an activation
/// swaps in a new snapshot while the request awaits the LLM.
#[derive(Default)]
pub struct ActiveSnapshot {
    pub revision_id: Option<u64>,
    pub invalid_reason: Option<&'static str>,
    failures: Mutex<std::collections::HashSet<String>>,
    evaluators: Vec<EvaluatorDef>,
    compiled: HashMap<PathBuf, Arc<CompiledEvaluator>>,
    schemas: HashMap<String, Arc<CompiledSchema>>,
    patronus: PatronusSessions,
}

impl ActiveSnapshot {
    pub(crate) fn patronus(&self, def: &PatronusDef) -> Option<Arc<PatronusRuntime>> {
        self.patronus
            .runtime(self.patronus.paths.get(&def.model_dir)?, def.model)
            .cloned()
    }

    /// Failures are limited to configured evaluators and belong to this revision.
    pub fn record_failure(&self, evaluator: &str) {
        if self.evaluators.iter().any(|entry| entry.name == evaluator) {
            match self.failures.lock() {
                Ok(mut failures) => {
                    failures.insert(evaluator.to_owned());
                }
                Err(error) => tracing::error!(%error, "evaluator readiness lock unavailable"),
            }
        }
    }

    pub fn record_success(&self, evaluator: &str) {
        match self.failures.lock() {
            Ok(mut failures) => {
                failures.remove(evaluator);
            }
            Err(error) => tracing::error!(%error, "evaluator readiness lock unavailable"),
        }
    }

    pub fn status(
        &self,
        namespace: &str,
        posture: wanaku_types::governance::GovernancePosture,
    ) -> crate::api::EvaluatorStatus {
        use crate::api::EvaluatorReadiness;
        use wanaku_types::governance::EnforcementMode;
        let (state, reason) = if posture.mode == EnforcementMode::Disabled {
            (EvaluatorReadiness::Disabled, "governance_disabled")
        } else if let Some(reason) = self.invalid_reason {
            (EvaluatorReadiness::Invalid, reason)
        } else if !self.evaluators.iter().any(|entry| {
            entry
                .trigger
                .namespace
                .as_deref()
                .is_none_or(|scope| scope == namespace)
        }) {
            (EvaluatorReadiness::Unconfigured, "no_evaluators_configured")
        } else {
            self.execution_status(namespace)
        };
        crate::api::EvaluatorStatus {
            namespace: namespace.to_owned(),
            state,
            reason_code: reason.to_owned(),
            revision_id: self.revision_id,
            posture,
        }
    }

    fn execution_status(&self, namespace: &str) -> (crate::api::EvaluatorReadiness, &'static str) {
        use crate::api::EvaluatorReadiness;
        let Ok(failures) = self.failures.lock() else {
            return (EvaluatorReadiness::Invalid, "runtime_unavailable");
        };
        let failed = self.evaluators.iter().any(|entry| {
            failures.contains(&entry.name)
                && entry
                    .trigger
                    .namespace
                    .as_deref()
                    .is_none_or(|scope| scope == namespace)
        });
        if failed {
            (EvaluatorReadiness::Degraded, "evaluation_failed")
        } else {
            (EvaluatorReadiness::Ready, "configuration_ready")
        }
    }

    #[must_use]
    pub fn list_evaluators(&self) -> Vec<EvaluatorDef> {
        self.evaluators.clone()
    }

    #[must_use]
    pub fn find_matching(&self, method: &str, namespace: &str) -> Option<EvaluatorDef> {
        self.evaluators
            .iter()
            .find(|e| e.trigger.matches(method, namespace))
            .cloned()
    }

    #[must_use]
    pub fn get_compiled_schema(&self, evaluator_name: &str) -> Option<Arc<CompiledSchema>> {
        self.schemas.get(evaluator_name).cloned()
    }

    #[must_use]
    pub fn get_compiled(&self, path: &Path) -> Option<Arc<CompiledEvaluator>> {
        self.compiled.get(path).cloned()
    }
}

/// Shared state for the evaluator engine.
/// Holds the active configuration snapshot, LLM connections, and the
/// revision store.
#[derive(Clone)]
pub struct EvaluatorState {
    active: Arc<RwLock<Arc<ActiveSnapshot>>>,
    connections: Arc<RwLock<HashMap<String, LlmConnection>>>,
    system_one_connections: Arc<RwLock<HashMap<String, SystemOneConnection>>>,
    opa_clients: Arc<RwLock<HashMap<String, wanaku_infra::opa::OpaClient>>>,
    metrics: Option<MetricsStore>,
    revisions: RevisionStore,
    /// Serializes revision commit and snapshot installation so that revision
    /// metadata and the active snapshot can never describe different
    /// configurations under concurrent activations.
    activation: Arc<Mutex<()>>,
    processor_runner: ProcessorRunner,
}

impl EvaluatorState {
    #[must_use]
    pub fn new() -> Self {
        Self {
            active: Arc::new(RwLock::new(Arc::new(ActiveSnapshot::default()))),
            connections: Arc::new(RwLock::new(HashMap::new())),
            system_one_connections: Arc::new(RwLock::new(HashMap::new())),
            opa_clients: Arc::new(RwLock::new(HashMap::new())),
            metrics: None,
            revisions: RevisionStore::new(),
            activation: Arc::new(Mutex::new(())),
            processor_runner: ProcessorRunner::default(),
        }
    }

    /// Replace the bounded runner for production processor execution.
    #[must_use]
    pub fn with_processor_runner(mut self, runner: ProcessorRunner) -> Self {
        self.processor_runner = runner;
        self
    }

    #[must_use]
    pub const fn processor_runner(&self) -> &ProcessorRunner {
        &self.processor_runner
    }

    pub fn with_metrics(mut self, store: MetricsStore) -> Self {
        self.metrics = Some(store);
        self
    }

    /// Replace the revision store with a persistence-backed one and load the
    /// persisted history (revisions, active pointer, ID counter).
    ///
    /// This does NOT install a runtime snapshot: the persisted active revision
    /// is re-validated, re-compiled, and installed later by
    /// [`Self::reconcile_startup`], after config-only LLM connections are
    /// loaded. Call during startup construction, before the state is shared or
    /// cloned into the pipeline.
    #[must_use]
    pub fn with_revision_persistence(
        mut self,
        backend: Arc<dyn crate::revision_persistence::RevisionPersistence>,
    ) -> Self {
        self.revisions = RevisionStore::with_persistence(backend);
        if let Some(reason) = self.revisions.load_error() {
            self.mark_invalid(reason);
        }
        self
    }

    /// Reconcile the startup configuration with any persisted active revision
    /// and install the resulting runtime snapshot.
    ///
    /// Call once at startup, AFTER LLM connections are loaded, so activation can
    /// validate connection references exactly as it does at runtime. Behavior:
    ///
    /// - Startup config present and byte-identical to the persisted active
    ///   revision: keep that revision active and record no new one, but still
    ///   re-validate and re-compile it and install the snapshot (decision #1).
    /// - Startup config present and different (or no active revision): activate
    ///   it as a new revision through [`Self::try_activate`].
    /// - No startup config: re-activate the persisted active revision, if any,
    ///   without recording a new revision.
    ///
    /// Every path runs the same validation and compilation as a normal
    /// activation and fails closed. A restart therefore behaves exactly like a
    /// first boot with the same configuration: a revision that no longer
    /// validates or compiles on this host does not silently stay active — a
    /// rejected revision is recorded and the runtime is left without it.
    pub fn reconcile_startup(&self, startup_defs: Option<Vec<EvaluatorDef>>) {
        if self.active_config().invalid_reason.is_some() {
            return;
        }
        let active = self.revisions.active_revision();
        match startup_defs {
            Some(defs) if !Self::matches_active(active.as_ref(), &defs) => {
                match self.try_activate(defs, RevisionOrigin::Startup, None, None) {
                    Ok(rev) => tracing::info!(
                        revision_id = rev.metadata.id,
                        "startup evaluator revision activated"
                    ),
                    Err(error) => {
                        self.mark_invalid("configuration_invalid");
                        tracing::error!(%error, "startup evaluator configuration rejected");
                    }
                }
            }
            _ => self.reinstall_active_revision(),
        }
    }

    /// Whether `defs` is byte-identical to the given active revision's
    /// configuration. False when there is no active revision or either checksum
    /// cannot be computed.
    fn matches_active(active: Option<&Revision>, defs: &[EvaluatorDef]) -> bool {
        let Some(active) = active else {
            return false;
        };
        match (
            crate::revision::config_checksum(&active.evaluators),
            crate::revision::config_checksum(defs),
        ) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        }
    }

    /// Re-validate, re-compile, and install the already-recorded active revision
    /// as the live runtime snapshot, WITHOUT recording any new revision.
    ///
    /// This re-applies a revision that already exists in history, so it never
    /// appends to that history: doing so on every restart would churn the
    /// bounded history and, on a host where the revision no longer compiles,
    /// eventually evict all legitimate rollback history. Any failure (validation
    /// or compilation) is logged and leaves the runtime empty (fail closed). The
    /// revision stays as it was recorded; the failure is an operational
    /// condition of this host, surfaced through logs rather than history.
    fn reinstall_active_revision(&self) {
        let _activation = self.lock_activation();
        let Some(active) = self.revisions.active_revision() else {
            return;
        };
        let revision_id = active.metadata.id;
        let prepared = self
            .validate_definitions(&active.evaluators)
            .map_err(|error| error.to_string())
            .and_then(|()| compile_snapshot(&active.evaluators, &self.active_config()));
        let mut snapshot = match prepared {
            Ok(snapshot) => snapshot,
            Err(error) => {
                tracing::error!(revision_id, %error, "persisted evaluator revision rejected on this host");
                self.mark_invalid("configuration_invalid");
                return;
            }
        };
        snapshot.revision_id = Some(revision_id);
        match self.active.write() {
            Ok(mut active) => {
                self.update_metrics(&snapshot);
                *active = Arc::new(snapshot);
                tracing::info!(
                    revision_id,
                    "restored active evaluator revision from persistence"
                );
            }
            Err(error) => tracing::error!(%error, "evaluator runtime unavailable"),
        }
    }

    /// Return a reference to the revision store for query operations.
    #[must_use]
    pub const fn revision_store(&self) -> &RevisionStore {
        &self.revisions
    }
}

impl Default for EvaluatorState {
    fn default() -> Self {
        Self::new()
    }
}

impl EvaluatorState {
    /// Load named LLM connections from config. Config-only: there is no
    /// management API route that calls this, so connections can never be
    /// set or changed at runtime by a client.
    ///
    /// Rejects the whole set (loading none) if any name is empty or
    /// duplicated, or an API key environment reference cannot be resolved.
    /// A silent first/last-wins collision would leave an
    /// evaluator referencing that name wired to the wrong endpoint and
    /// credential without any operator-visible signal.
    pub fn load_llm_connections(&self, connections: Vec<LlmConnection>) -> Result<(), String> {
        self.load_llm_connections_with_env(connections, |name| std::env::var(name))
    }

    fn load_llm_connections_with_env(
        &self,
        connections: Vec<LlmConnection>,
        lookup: impl Fn(&str) -> Result<String, std::env::VarError>,
    ) -> Result<(), String> {
        let mut seen = std::collections::HashSet::new();
        for conn in &connections {
            if conn.name.is_empty() {
                return Err("llm connection name must not be empty".to_owned());
            }
            if !seen.insert(&conn.name) {
                return Err(format!("duplicate llm connection name: '{}'", conn.name));
            }
        }

        let count = connections.len();
        let map = connections
            .into_iter()
            .map(|mut connection| {
                connection.resolve_api_key(&lookup)?;
                Ok((connection.name.clone(), connection))
            })
            .collect::<Result<_, String>>()?;
        *self
            .connections
            .write()
            .map_err(|_| "LLM connection registry unavailable".to_owned())? = map;
        tracing::info!(count = count, "LLM connections loaded from config");
        Ok(())
    }

    pub fn get_llm_connection(&self, name: &str) -> Option<LlmConnection> {
        self.connections
            .read()
            .ok()
            .and_then(|guard| guard.get(name).cloned())
    }

    /// Load named TypeSafe System One connections from startup configuration.
    /// Reject the complete set if a name or API key environment reference is invalid.
    pub fn load_system_one_connections(
        &self,
        connections: Vec<SystemOneConnection>,
    ) -> Result<(), String> {
        self.load_system_one_connections_with_env(connections, |name| std::env::var(name))
    }

    fn load_system_one_connections_with_env(
        &self,
        connections: Vec<SystemOneConnection>,
        lookup: impl Fn(&str) -> Result<String, std::env::VarError>,
    ) -> Result<(), String> {
        let mut seen = std::collections::HashSet::new();
        for connection in &connections {
            if connection.name.is_empty() {
                return Err("TypeSafe System One connection name must not be empty".to_owned());
            }
            if !seen.insert(&connection.name) {
                return Err(format!(
                    "duplicate TypeSafe System One connection name: '{}'",
                    connection.name
                ));
            }
        }
        let count = connections.len();
        let map = connections
            .into_iter()
            .map(|mut connection| {
                connection.resolve_api_key(&lookup)?;
                Ok((connection.name.clone(), connection))
            })
            .collect::<Result<_, String>>()?;
        *self
            .system_one_connections
            .write()
            .map_err(|_| "TypeSafe connection registry unavailable".to_owned())? = map;
        tracing::info!(count, "TypeSafe System One connections loaded from config");
        Ok(())
    }

    pub fn get_system_one_connection(&self, name: &str) -> Option<SystemOneConnection> {
        self.system_one_connections
            .read()
            .ok()
            .and_then(|guard| guard.get(name).cloned())
    }

    /// Load named OPA connections from startup configuration. Every
    /// connection must be valid, or no connection is loaded.
    pub fn load_opa_connections(&self, connections: &[OpaConnection]) -> Result<(), String> {
        let mut clients = HashMap::new();
        for connection in connections {
            if connection.name.is_empty() {
                return Err("OPA connection name must not be empty".to_owned());
            }
            if clients.contains_key(&connection.name) {
                return Err(format!(
                    "duplicate OPA connection name: '{}'",
                    connection.name
                ));
            }
            clients.insert(connection.name.clone(), connection.client()?);
        }
        let count = clients.len();
        *self
            .opa_clients
            .write()
            .map_err(|_| "OPA connection registry unavailable".to_owned())? = clients;
        tracing::info!(count, "OPA connections loaded from config");
        Ok(())
    }

    pub fn get_opa_client(&self, name: &str) -> Option<wanaku_infra::opa::OpaClient> {
        self.opa_clients
            .read()
            .ok()
            .and_then(|guard| guard.get(name).cloned())
    }

    /// Names of configured connections, for display/selection — never the
    /// model, URL, or credential, so this endpoint has nothing worth leaking.
    /// Sorted for a stable, deterministic order — `HashMap` iteration order
    /// is randomized per process and would otherwise vary across restarts
    /// even with an unchanged config.
    pub fn list_llm_connections(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .connections
            .read()
            .map(|guard| guard.keys().cloned().collect())
            .unwrap_or_default();
        names.sort();
        names
    }

    /// Seed the active snapshot directly, bypassing validation and revision
    /// recording.
    ///
    /// This is a TEST-ONLY helper. It compiles WASM and schemas leniently
    /// (dropping errors) and installs the definitions without recording a
    /// revision, so runtime state and revision history would diverge. It is
    /// gated behind the `test-util` feature and must never be used in
    /// production. The production path is [`Self::try_activate`], which
    /// validates, records a revision, and fails closed on any compilation
    /// error.
    #[cfg(any(test, feature = "test-util"))]
    pub fn load_evaluators(&self, defs: Vec<EvaluatorDef>) {
        let compiled = compile_wasm_map(&defs);
        let schemas = compile_schema_map(&defs);
        let _activation = self.lock_activation();
        if let Err(reason) = self.install_snapshot(defs, compiled, schemas, None) {
            tracing::error!(reason, "failed to seed evaluator snapshot");
        }
    }

    /// Validate, compile, and atomically activate a new evaluator
    /// configuration as a versioned revision.
    ///
    /// Serialize preparation and commit so each activation can reuse sessions
    /// from the current snapshot. Requests keep using their existing snapshots.
    pub fn try_activate(
        &self,
        defs: Vec<EvaluatorDef>,
        origin: RevisionOrigin,
        actor: Option<String>,
        expected_revision: Option<u64>,
    ) -> Result<Revision, RevisionError> {
        let _activation = self.lock_activation();
        let active = self
            .try_active_config()
            .map_err(|reason| RevisionError::ValidationFailed(reason.to_owned()))?;
        self.validate_definitions(&defs)?;
        self.revisions.check_expected_revision(expected_revision)?;
        let prepared = compile_snapshot(&defs, &active);
        let mut params = RecordRevisionParams {
            evaluators: defs,
            origin,
            actor,
            expected_revision,
            activate: true,
            failure_reason: None,
        };
        match prepared {
            Ok(snapshot) => self.commit_snapshot(snapshot, &params),
            Err(reason) => {
                params.activate = false;
                params.failure_reason = Some(reason);
                self.reject_config(&params)
            }
        }
    }

    fn validate_definitions(&self, defs: &[EvaluatorDef]) -> Result<(), RevisionError> {
        validate_evaluator_names(defs)?;
        validate_triggers(defs)?;
        self.validate_engines(defs)
    }

    /// Hold the snapshot lock during the revision commit; publish only after persistence succeeds.
    fn commit_snapshot(
        &self,
        mut snapshot: ActiveSnapshot,
        params: &RecordRevisionParams,
    ) -> Result<Revision, RevisionError> {
        let mut active = self
            .active
            .write()
            .map_err(|_| RevisionError::ValidationFailed("runtime_unavailable".to_owned()))?;
        let revision = self.revisions.commit_revision(params)?;
        snapshot.revision_id = Some(revision.metadata.id);
        self.update_metrics(&snapshot);
        *active = Arc::new(snapshot);
        drop(active);
        Ok(revision)
    }

    /// Restore a previous revision's configuration as a new active revision.
    ///
    /// The restored configuration is re-validated and re-compiled. A new
    /// revision ID is assigned; historical data is never mutated.
    pub fn rollback(
        &self,
        source_id: u64,
        actor: Option<String>,
        expected_revision: Option<u64>,
    ) -> Result<Revision, RevisionError> {
        let defs = self
            .revisions
            .restore_revision(source_id, expected_revision)?;
        self.try_activate(defs, RevisionOrigin::Api, actor, expected_revision)
    }

    fn reject_config(&self, params: &RecordRevisionParams) -> Result<Revision, RevisionError> {
        let failure_reason = params.failure_reason.clone().unwrap_or_default();
        tracing::warn!(
            errors = %failure_reason,
            "evaluator configuration rejected: validation/compilation failed"
        );
        let _rejected = self.revisions.record_revision(params)?;
        Err(RevisionError::ValidationFailed(failure_reason))
    }

    /// Acquire the activation lock, recovering from poisoning. The critical
    /// section it guards performs no operation that can panic, so a poisoned
    /// lock indicates an unrelated panic elsewhere; the guarded data is `()`
    /// and remains valid, so recovery is safe.
    fn lock_activation(&self) -> MutexGuard<'_, ()> {
        match self.activation.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// Return the current active snapshot. Cloning the `Arc` is cheap and lets
    /// a caller work against a stable, self-consistent configuration even if an
    /// activation swaps in a new snapshot concurrently.
    ///
    /// A request must capture the snapshot once at its start and resolve every
    /// per-request artifact (evaluator definition, result schema, WASM
    /// processor) from that same handle, so it never mixes artifacts from
    /// different revisions across an `await`.
    #[must_use]
    pub fn active_config(&self) -> Arc<ActiveSnapshot> {
        self.try_active_config().unwrap_or_else(|reason| {
            Arc::new(ActiveSnapshot {
                invalid_reason: Some(reason),
                ..ActiveSnapshot::default()
            })
        })
    }

    pub fn try_active_config(&self) -> Result<Arc<ActiveSnapshot>, &'static str> {
        if self.connections.is_poisoned()
            || self.system_one_connections.is_poisoned()
            || self.opa_clients.is_poisoned()
            || self.activation.is_poisoned()
        {
            return Err("runtime_unavailable");
        }
        self.active
            .read()
            .map(|guard| Arc::clone(&guard))
            .map_err(|_| "runtime_unavailable")
    }

    /// Startup errors remain visible and cannot become an ordinary no-match.
    pub fn mark_invalid(&self, reason: &'static str) {
        match self.active.write() {
            Ok(mut active) => {
                *active = Arc::new(ActiveSnapshot {
                    invalid_reason: Some(reason),
                    ..ActiveSnapshot::default()
                });
            }
            Err(error) => tracing::error!(%error, "evaluator runtime unavailable"),
        }
    }

    /// Bundle the config-derived state into an immutable snapshot and replace
    /// the active one in a single `Arc` swap. Callers must hold the activation
    /// lock so the snapshot swap stays paired with its revision commit.
    #[cfg(any(test, feature = "test-util"))]
    fn install_snapshot(
        &self,
        evaluators: Vec<EvaluatorDef>,
        compiled: HashMap<PathBuf, Arc<CompiledEvaluator>>,
        schemas: HashMap<String, Arc<CompiledSchema>>,
        revision_id: Option<u64>,
    ) -> Result<(), &'static str> {
        let snapshot = Arc::new(ActiveSnapshot {
            revision_id,
            invalid_reason: None,
            failures: Mutex::default(),
            evaluators,
            compiled,
            schemas,
            ..ActiveSnapshot::default()
        });
        let mut guard = self.active.write().map_err(|_| "runtime_unavailable")?;
        self.update_metrics(&snapshot);
        *guard = snapshot;
        Ok(())
    }

    fn update_metrics(&self, snapshot: &ActiveSnapshot) {
        if let Some(ref store) = self.metrics {
            store.set_evaluators_loaded(snapshot.evaluators.len() as u64);
            store.set_wasm_compiled(snapshot.compiled.len() as u64);
        }
    }

    pub fn list_evaluators(&self) -> Vec<EvaluatorDef> {
        self.active_config().list_evaluators()
    }

    pub fn find_matching(&self, method: &str, namespace: &str) -> Option<EvaluatorDef> {
        self.active_config().find_matching(method, namespace)
    }

    pub fn get_compiled_schema(&self, evaluator_name: &str) -> Option<Arc<CompiledSchema>> {
        self.active_config().get_compiled_schema(evaluator_name)
    }

    pub fn get_compiled(&self, path: &Path) -> Option<Arc<CompiledEvaluator>> {
        self.active_config().get_compiled(path)
    }

    /// Validate the selected engine for every evaluator.
    pub(crate) fn validate_engines(&self, defs: &[EvaluatorDef]) -> Result<(), RevisionError> {
        let llm_connections = read_registry(&self.connections, "LLM")?;
        let system_one_connections =
            read_registry(&self.system_one_connections, "TypeSafe System One")?;
        let opa_clients = read_registry(&self.opa_clients, "OPA")?;
        for def in defs {
            match &def.engine {
                EvaluationEngine::Llm(llm) if !llm_connections.contains_key(&llm.connection) => {
                    return Err(unknown_connection(&def.name, "llm", &llm.connection));
                }
                EvaluationEngine::TypesafeSystemOne(system_one)
                    if !system_one_connections.contains_key(&system_one.connection) =>
                {
                    let connection = &system_one.connection;
                    return Err(unknown_connection(
                        &def.name,
                        "TypeSafe System One",
                        connection,
                    ));
                }
                EvaluationEngine::Opa(opa) => {
                    validate_opa_engine(&def.name, opa, &opa_clients)?;
                }
                EvaluationEngine::Patronus(patronus) => patronus.validate(&def.name)?,
                _ => {}
            }
        }
        Ok(())
    }
}

fn read_registry<'a, T>(
    lock: &'a RwLock<T>,
    kind: &str,
) -> Result<std::sync::RwLockReadGuard<'a, T>, RevisionError> {
    lock.read().map_err(|_| {
        RevisionError::ValidationFailed(format!("{kind} connection registry lock poisoned"))
    })
}

fn unknown_connection(evaluator: &str, kind: &str, connection: &str) -> RevisionError {
    RevisionError::ValidationFailed(format!(
        "evaluator '{evaluator}': unknown {kind} connection '{connection}'"
    ))
}

/// Checks that an OPA evaluator names a known connection and a valid decision path.
fn validate_opa_engine(
    evaluator: &str,
    opa: &crate::config::OpaDef,
    clients: &HashMap<String, wanaku_infra::opa::OpaClient>,
) -> Result<(), RevisionError> {
    if !clients.contains_key(&opa.connection) {
        return Err(unknown_connection(evaluator, "OPA", &opa.connection));
    }
    crate::engines::opa::validate_decision_path(&opa.decision_path).map_err(|error| {
        RevisionError::ValidationFailed(format!("evaluator '{evaluator}': {error}"))
    })
}

fn compile_snapshot(
    defs: &[EvaluatorDef],
    active: &ActiveSnapshot,
) -> Result<ActiveSnapshot, String> {
    let (compiled, wasm_errors) = compile_wasm_map_with_errors(defs);
    let (schemas, schema_errors) = try_compile_schemas(defs);
    let errors = collect_errors(wasm_errors, schema_errors);
    if !errors.is_empty() {
        return Err(errors.join("; "));
    }
    Ok(ActiveSnapshot {
        patronus: prepare_patronus(defs, active)?,
        evaluators: defs.to_vec(),
        compiled,
        schemas,
        ..ActiveSnapshot::default()
    })
}

#[derive(Default)]
struct PatronusSessions {
    /// Keep the configured paths for request lookup and for an active path that disappears.
    paths: HashMap<PathBuf, PathBuf>,
    /// Share the already verified session among all aliases of a directory.
    runtimes: HashMap<PathBuf, Arc<PatronusRuntime>>,
}

impl PatronusSessions {
    fn runtime(&self, directory: &Path, model: PatronusModel) -> Option<&Arc<PatronusRuntime>> {
        self.runtimes
            .get(directory)
            .filter(|runtime| runtime.model() == model)
    }

    fn resolve(&self, def: &PatronusDef) -> Result<PathBuf, String> {
        match def.model_dir.canonicalize() {
            Ok(directory) => Ok(directory),
            Err(error) => self
                .paths
                .get(&def.model_dir)
                .filter(|directory| {
                    error.kind() == std::io::ErrorKind::NotFound
                        && self.runtime(directory, def.model).is_some()
                })
                .cloned()
                .ok_or_else(|| format!("failed to resolve Patronus model directory: {error}")),
        }
    }

    fn prepare(&mut self, def: &PatronusDef, active: &Self) -> Result<(), String> {
        use std::collections::hash_map::Entry;

        let directory = active.resolve(def)?;
        match self.runtimes.entry(directory.clone()) {
            Entry::Occupied(entry) if entry.get().model() != def.model => {
                return Err("Patronus model directory is shared across different models".to_owned());
            }
            Entry::Occupied(_) => {}
            Entry::Vacant(entry) => {
                let runtime = match active.runtime(&directory, def.model) {
                    Some(runtime) => Arc::clone(runtime),
                    None => Arc::new(PatronusRuntime::load(&PatronusDef {
                        model_dir: directory.clone(),
                        ..def.clone()
                    })?),
                };
                entry.insert(runtime);
            }
        }
        self.paths.insert(def.model_dir.clone(), directory);
        Ok(())
    }
}

fn prepare_patronus(
    defs: &[EvaluatorDef],
    active: &ActiveSnapshot,
) -> Result<PatronusSessions, String> {
    let mut sessions = PatronusSessions::default();
    for evaluator in defs {
        if let EvaluationEngine::Patronus(def) = &evaluator.engine {
            sessions
                .prepare(def, &active.patronus)
                .map_err(|error| format!("evaluator '{}': {error}", evaluator.name))?;
        }
    }
    Ok(sessions)
}

/// Best-effort WASM compilation, silently dropping any module that fails.
/// Test-only: serves [`EvaluatorState::load_evaluators`]. The production path
/// uses [`compile_wasm_map_with_errors`] so `try_activate` can fail closed.
#[cfg(any(test, feature = "test-util"))]
fn compile_wasm_map(defs: &[EvaluatorDef]) -> HashMap<PathBuf, Arc<CompiledEvaluator>> {
    let (compiled, _) = compile_wasm_map_with_errors(defs);
    compiled
}

/// Best-effort compilation of all result schemas, silently dropping any that
/// fail. Test-only: serves [`EvaluatorState::load_evaluators`]. The production
/// path uses [`try_compile_schemas`] so `try_activate` can surface errors.
#[cfg(any(test, feature = "test-util"))]
fn compile_schema_map(defs: &[EvaluatorDef]) -> HashMap<String, Arc<CompiledSchema>> {
    let (schemas, _) = try_compile_schemas(defs);
    schemas
}

fn compile_wasm_map_with_errors(
    defs: &[EvaluatorDef],
) -> (HashMap<PathBuf, Arc<CompiledEvaluator>>, Vec<String>) {
    let mut compiled = HashMap::new();
    let mut errors = Vec::new();
    for def in defs {
        for path in collect_wasm_paths(def) {
            if compiled.contains_key(&path) {
                continue;
            }
            match compile_single_wasm(&def.name, &path) {
                Ok(module) => {
                    compiled.insert(path, module);
                }
                Err(msg) => errors.push(msg),
            }
        }
    }
    (compiled, errors)
}

fn compile_single_wasm(name: &str, path: &Path) -> Result<Arc<CompiledEvaluator>, String> {
    match CompiledEvaluator::from_file(name, path) {
        Ok(module) => {
            tracing::info!(evaluator = %name, path = %path.display(), "compiled WASM action module");
            Ok(Arc::new(module))
        }
        Err(e) => {
            tracing::error!(evaluator = %name, path = %path.display(), error = %e, "failed to compile WASM action module");
            Err(format!(
                "evaluator '{name}': WASM compilation failed for {}: {e}",
                path.display()
            ))
        }
    }
}

fn collect_errors(wasm_errors: Vec<String>, schema_errors: Vec<String>) -> Vec<String> {
    let mut all = Vec::with_capacity(wasm_errors.len() + schema_errors.len());
    all.extend(wasm_errors);
    all.extend(schema_errors);
    all
}

/// Try to compile all result schemas. Returns the compiled map and a list of
/// error messages for any schemas that failed compilation.
fn try_compile_schemas(
    defs: &[EvaluatorDef],
) -> (HashMap<String, Arc<CompiledSchema>>, Vec<String>) {
    let mut schemas = HashMap::new();
    let mut errors = Vec::new();

    for def in defs {
        if let crate::config::EvaluationEngine::Llm(llm) = &def.engine
            && let Some(schema_val) = &llm.result_schema
        {
            match CompiledSchema::compile(schema_val) {
                Some(compiled) => {
                    tracing::info!(evaluator = %def.name, "compiled result schema");
                    schemas.insert(def.name.clone(), Arc::new(compiled));
                }
                None => {
                    let msg = format!("evaluator '{}': result schema compilation failed", def.name);
                    errors.push(msg);
                }
            }
        }
    }

    (schemas, errors)
}

/// Validate that all evaluator names are non-empty and unique.
pub(crate) fn validate_evaluator_names(defs: &[EvaluatorDef]) -> Result<(), RevisionError> {
    let mut seen = std::collections::HashSet::new();
    for def in defs {
        if def.name.is_empty() {
            return Err(RevisionError::ValidationFailed(
                "evaluator name must not be empty".to_owned(),
            ));
        }
        if !seen.insert(&def.name) {
            return Err(RevisionError::ValidationFailed(format!(
                "duplicate evaluator name: '{}'",
                def.name
            )));
        }
    }
    Ok(())
}

/// Validate that all triggers reference valid methods.
pub(crate) fn validate_triggers(defs: &[EvaluatorDef]) -> Result<(), RevisionError> {
    for def in defs {
        if def.trigger.method.is_empty() {
            return Err(RevisionError::ValidationFailed(format!(
                "evaluator '{}': trigger method must not be empty",
                def.name
            )));
        }
    }
    Ok(())
}

fn collect_wasm_paths(def: &EvaluatorDef) -> Vec<PathBuf> {
    vec![def.processor.path.clone()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{LlmConnection, LlmDef, LlmOperation, ProcessorRef, TriggerDef};
    use wanaku_types::registry::DEFAULT_NAMESPACE;
    use wanaku_types::{TOOLS_CALL, TOOLS_LIST};

    fn test_evaluator(name: &str) -> EvaluatorDef {
        EvaluatorDef {
            name: name.to_owned(),
            trigger: TriggerDef {
                method: TOOLS_CALL.to_owned(),
                namespace: None,
            },
            engine: crate::config::EvaluationEngine::Llm(LlmDef {
                operation: LlmOperation::Classify,
                prompt: "test".to_owned(),
                connection: "test-connection".to_owned(),
                result_schema: None,
            }),
            processor: ProcessorRef {
                path: PathBuf::from("/test.wasm"),
            },
        }
    }

    fn connection(name: &str) -> LlmConnection {
        LlmConnection {
            name: name.to_owned(),
            model: "llama3.2".to_owned(),
            url: "http://localhost:11434".to_owned(),
            api_key: String::new(),
        }
    }

    fn system_one_connection(name: &str) -> SystemOneConnection {
        SystemOneConnection {
            name: name.to_owned(),
            model: "jev-latest".to_owned(),
            url: "https://api.typesafe.ai".to_owned(),
            api_key: "secret".to_owned(),
        }
    }

    // ---- validate_evaluator_names ----

    #[test]
    fn validate_names_accepts_unique_non_empty() {
        let defs = vec![test_evaluator("a"), test_evaluator("b")];
        assert!(validate_evaluator_names(&defs).is_ok());
    }

    #[test]
    fn validate_names_rejects_empty() {
        let defs = vec![test_evaluator("")];
        assert!(validate_evaluator_names(&defs).is_err());
    }

    #[test]
    fn validate_names_rejects_duplicates() {
        let defs = vec![test_evaluator("dup"), test_evaluator("dup")];
        assert!(validate_evaluator_names(&defs).is_err());
    }

    // ---- validate_triggers ----

    #[test]
    fn validate_triggers_accepts_non_empty_method() {
        let defs = vec![test_evaluator("a")];
        assert!(validate_triggers(&defs).is_ok());
    }

    #[test]
    fn validate_triggers_rejects_empty_method() {
        let mut def = test_evaluator("a");
        def.trigger.method = String::new();
        assert!(validate_triggers(&[def]).is_err());
    }

    // ---- collect_errors / collect_wasm_paths ----

    #[test]
    fn collect_errors_concatenates() {
        let out = collect_errors(
            vec!["w1".to_owned()],
            vec!["s1".to_owned(), "s2".to_owned()],
        );
        assert_eq!(out, vec!["w1", "s1", "s2"]);
    }

    #[test]
    fn collect_wasm_paths_returns_processor_path() {
        let def = test_evaluator("a");
        assert_eq!(collect_wasm_paths(&def), vec![PathBuf::from("/test.wasm")]);
    }

    // ---- matches_active ----

    #[test]
    fn matches_active_is_false_without_active_revision() {
        assert!(!EvaluatorState::matches_active(
            None,
            &[test_evaluator("a")]
        ));
    }

    // ---- load_llm_connections ----

    #[test]
    fn load_connections_accepts_unique() {
        let state = EvaluatorState::new();
        assert!(
            state
                .load_llm_connections(vec![connection("a"), connection("b")])
                .is_ok()
        );
        assert_eq!(state.list_llm_connections(), vec!["a", "b"]);
    }

    #[test]
    fn load_connections_resolves_environment_key_once() {
        let state = EvaluatorState::new();
        let mut conn = connection("remote");
        conn.api_key = "env:LLM_API_KEY".to_owned();
        assert!(
            state
                .load_llm_connections_with_env(vec![conn], |name| {
                    assert_eq!(name, "LLM_API_KEY");
                    Ok("env:resolved-secret".to_owned())
                })
                .is_ok()
        );
        assert_eq!(
            state.get_llm_connection("remote").map(|conn| conn.api_key),
            Some("env:resolved-secret".to_owned())
        );
    }

    #[test]
    fn load_connections_preserves_literal_and_empty_keys() {
        let state = EvaluatorState::new();
        let mut literal = connection("literal");
        literal.api_key = "sk-literal".to_owned();
        assert!(
            state
                .load_llm_connections_with_env(vec![literal, connection("local")], |_| Err(
                    std::env::VarError::NotPresent
                ),)
                .is_ok()
        );
        assert_eq!(
            state.get_llm_connection("literal").map(|conn| conn.api_key),
            Some("sk-literal".to_owned())
        );
        assert_eq!(
            state.get_llm_connection("local").map(|conn| conn.api_key),
            Some(String::new())
        );
    }

    #[test]
    fn load_connections_rejects_invalid_environment_keys_atomically() {
        for (reference, value) in [
            ("env:", Ok("secret".to_owned())),
            ("env:MISSING", Err(std::env::VarError::NotPresent)),
            ("env:EMPTY", Ok(String::new())),
            (
                "env:NON_UNICODE",
                Err(std::env::VarError::NotUnicode(std::ffi::OsString::from(
                    "secret-non-unicode",
                ))),
            ),
        ] {
            let state = EvaluatorState::new();
            assert!(
                state
                    .load_llm_connections(vec![connection("existing")])
                    .is_ok()
            );
            let mut invalid = connection("invalid");
            invalid.api_key = reference.to_owned();
            let result = state
                .load_llm_connections_with_env(vec![connection("new"), invalid], |_| value.clone());
            assert!(
                result.is_err(),
                "invalid environment reference was accepted"
            );
            assert!(result.err().is_some_and(|error| !error.contains("secret")));
            assert_eq!(state.list_llm_connections(), vec!["existing"]);
        }
    }

    #[test]
    fn load_connections_rejects_empty_name() {
        let state = EvaluatorState::new();
        assert!(state.load_llm_connections(vec![connection("")]).is_err());
    }

    #[test]
    fn load_connections_rejects_duplicates_atomically() {
        let state = EvaluatorState::new();
        // Seed a valid connection first.
        state
            .load_llm_connections(vec![connection("existing")])
            .unwrap();
        // A batch with duplicates must be rejected wholesale and leave the
        // previously loaded set untouched.
        let err = state.load_llm_connections(vec![connection("dup"), connection("dup")]);
        assert!(err.is_err());
        assert_eq!(state.list_llm_connections(), vec!["existing"]);
    }

    #[test]
    fn get_llm_connection_returns_loaded_and_none_for_missing() {
        let state = EvaluatorState::new();
        state.load_llm_connections(vec![connection("a")]).unwrap();
        assert_eq!(
            state.get_llm_connection("a").map(|c| c.name),
            Some("a".to_owned())
        );
        assert!(state.get_llm_connection("missing").is_none());
    }

    #[test]
    fn load_system_one_connections_resolves_environment_key_once() {
        let state = EvaluatorState::new();
        let mut conn = system_one_connection("remote");
        conn.api_key = "env:TYPESAFE_API_KEY".to_owned();
        assert!(
            state
                .load_system_one_connections_with_env(vec![conn], |name| {
                    assert_eq!(name, "TYPESAFE_API_KEY");
                    Ok("env:resolved-secret".to_owned())
                })
                .is_ok()
        );
        assert_eq!(
            state
                .get_system_one_connection("remote")
                .map(|conn| conn.api_key),
            Some("env:resolved-secret".to_owned())
        );
    }

    #[test]
    fn load_system_one_connections_preserves_literal_and_empty_keys() {
        let state = EvaluatorState::new();
        let mut literal = system_one_connection("literal");
        literal.api_key = "sk-literal".to_owned();
        let mut local = system_one_connection("local");
        local.api_key = String::new();
        let lookups = std::cell::Cell::new(0);
        assert!(
            state
                .load_system_one_connections_with_env(vec![literal, local], |_| {
                    lookups.set(lookups.get() + 1);
                    Err(std::env::VarError::NotPresent)
                })
                .is_ok()
        );
        assert_eq!(lookups.get(), 0);
        assert_eq!(
            state
                .get_system_one_connection("literal")
                .map(|conn| conn.api_key),
            Some("sk-literal".to_owned())
        );
        assert_eq!(
            state
                .get_system_one_connection("local")
                .map(|conn| conn.api_key),
            Some(String::new())
        );
    }

    #[test]
    fn load_system_one_connections_rejects_invalid_environment_keys_atomically() {
        for (reference, value) in [
            ("env:", Ok("secret".to_owned())),
            ("env:MISSING", Err(std::env::VarError::NotPresent)),
            ("env:EMPTY", Ok(String::new())),
            (
                "env:NON_UNICODE",
                Err(std::env::VarError::NotUnicode(std::ffi::OsString::from(
                    "secret-non-unicode",
                ))),
            ),
        ] {
            let state = EvaluatorState::new();
            assert!(
                state
                    .load_system_one_connections(vec![system_one_connection("existing")])
                    .is_ok()
            );
            let mut invalid = system_one_connection("invalid");
            invalid.api_key = reference.to_owned();
            let result = state.load_system_one_connections_with_env(
                vec![system_one_connection("new"), invalid],
                |_| value.clone(),
            );
            assert!(result.err().is_some_and(|error| !error.contains("secret")));
            assert!(state.get_system_one_connection("existing").is_some());
            assert!(state.get_system_one_connection("new").is_none());
            assert!(state.get_system_one_connection("invalid").is_none());
        }
    }

    #[test]
    fn load_system_one_connections_rejects_duplicate_names() {
        let state = EvaluatorState::new();
        let result = state.load_system_one_connections(vec![
            system_one_connection("typesafe"),
            system_one_connection("typesafe"),
        ]);
        assert!(result.is_err());
        assert!(state.get_system_one_connection("typesafe").is_none());
    }

    #[test]
    fn list_llm_connections_is_sorted() {
        let state = EvaluatorState::new();
        state
            .load_llm_connections(vec![
                connection("zeta"),
                connection("alpha"),
                connection("mid"),
            ])
            .unwrap();
        assert_eq!(state.list_llm_connections(), vec!["alpha", "mid", "zeta"]);
    }

    // ---- validate_llm_connections ----

    #[test]
    fn validate_llm_connections_rejects_unknown_reference() {
        let state = EvaluatorState::new();
        // No connections loaded, so any reference is dangling.
        assert!(state.validate_engines(&[test_evaluator("a")]).is_err());
    }

    #[test]
    fn validate_llm_connections_accepts_known_reference() {
        let state = EvaluatorState::new();
        state
            .load_llm_connections(vec![connection("test-connection")])
            .unwrap();
        assert!(state.validate_engines(&[test_evaluator("a")]).is_ok());
    }

    fn opa_connection(name: &str) -> OpaConnection {
        OpaConnection {
            name: name.to_owned(),
            url: "http://127.0.0.1:8181".to_owned(),
            token: Some("secret".to_owned()),
            timeout_ms: 1000,
            ca_cert: None,
        }
    }

    fn opa_evaluator(connection: &str, decision_path: &str) -> EvaluatorDef {
        serde_json::from_value(serde_json::json!({
            "name": "opa", "trigger": { "method": "tools/call" },
            "engine": { "type": "opa", "connection": connection, "decision_path": decision_path },
            "processor": { "path": "/proc.wasm" }
        }))
        .unwrap()
    }

    #[test]
    fn load_opa_connections_rejects_duplicate_and_invalid_entries() {
        let state = EvaluatorState::new();
        let invalid = OpaConnection {
            url: "opa:8181".to_owned(),
            ..opa_connection("other")
        };
        for connections in [
            vec![opa_connection("opa"), opa_connection("opa")],
            vec![opa_connection("opa"), invalid],
            vec![opa_connection("")],
        ] {
            assert!(state.load_opa_connections(&connections).is_err());
            assert!(state.get_opa_client("opa").is_none());
        }
    }

    #[test]
    fn validate_opa_engine_requires_known_connection_and_valid_path() {
        let state = EvaluatorState::new();
        state
            .load_opa_connections(&[opa_connection("local-policy")])
            .unwrap();
        assert!(
            state
                .validate_engines(&[opa_evaluator("local-policy", "wanaku/tool_call/allow")])
                .is_ok()
        );
        assert!(
            state
                .validate_engines(&[opa_evaluator("missing", "wanaku/tool_call/allow")])
                .is_err()
        );
        assert!(
            state
                .validate_engines(&[opa_evaluator("local-policy", "/v1/data/x")])
                .is_err()
        );
    }

    #[test]
    fn readiness_tracks_failure_and_recovery() {
        use crate::api::EvaluatorReadiness;
        use wanaku_types::governance::GovernancePosture;
        let state = EvaluatorState::new();
        assert_eq!(
            state
                .active_config()
                .status("default", GovernancePosture::default())
                .state,
            EvaluatorReadiness::Unconfigured
        );
        state.load_evaluators(vec![test_evaluator("eval")]);
        let old = state.active_config();
        old.record_failure("unknown");
        assert_eq!(
            old.status("default", GovernancePosture::default()).state,
            EvaluatorReadiness::Ready
        );
        old.record_failure("eval");
        assert_eq!(
            old.status("default", GovernancePosture::default()).state,
            EvaluatorReadiness::Degraded
        );
        old.record_success("eval");
        assert_eq!(
            old.status("default", GovernancePosture::default()).state,
            EvaluatorReadiness::Ready
        );
    }

    #[test]
    fn readiness_failures_do_not_cross_revision_boundaries() {
        use crate::api::EvaluatorReadiness;
        use wanaku_types::governance::GovernancePosture;
        let state = EvaluatorState::new();
        state.load_evaluators(vec![test_evaluator("eval")]);
        let old = state.active_config();
        state.load_evaluators(vec![test_evaluator("eval")]);
        old.record_failure("eval");
        assert_eq!(
            state
                .active_config()
                .status("default", GovernancePosture::default())
                .state,
            EvaluatorReadiness::Ready
        );
    }

    #[test]
    fn namespace_without_applicable_evaluators_is_unconfigured() {
        use crate::api::EvaluatorReadiness;
        use wanaku_types::governance::GovernancePosture;
        let state = EvaluatorState::new();
        let mut def = test_evaluator("eval");
        def.trigger.namespace = Some("production".to_owned());
        state.load_evaluators(vec![def]);
        let snapshot = state.active_config();
        assert_eq!(
            snapshot
                .status("default", GovernancePosture::default())
                .state,
            EvaluatorReadiness::Unconfigured
        );
        assert_eq!(
            snapshot
                .status("production", GovernancePosture::default())
                .state,
            EvaluatorReadiness::Ready
        );
    }

    #[test]
    fn corrupt_persisted_history_is_invalid() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), "not json").unwrap();
        let backend = Arc::new(crate::revision_persistence::FileRevisionPersistence::new(
            file.path(),
        ));
        let state = EvaluatorState::new().with_revision_persistence(backend);
        state.reconcile_startup(None);
        assert_eq!(
            state.active_config().invalid_reason,
            Some("persisted_configuration_unavailable")
        );
    }

    #[test]
    fn invalid_startup_is_distinct_from_unconfigured() {
        use crate::api::EvaluatorReadiness;
        use wanaku_types::governance::GovernancePosture;
        let state = EvaluatorState::new();
        state.reconcile_startup(Some(vec![test_evaluator("eval")]));
        let status = state
            .active_config()
            .status("default", GovernancePosture::default());
        assert_eq!(status.state, EvaluatorReadiness::Invalid);
        assert_eq!(status.reason_code, "configuration_invalid");
    }

    // ---- find_matching via test-only seeding ----

    #[test]
    fn find_matching_returns_evaluator_for_matching_trigger() {
        let state = EvaluatorState::new();
        state.load_evaluators(vec![test_evaluator("eval-1")]);

        let found = state.find_matching(TOOLS_CALL, DEFAULT_NAMESPACE);
        assert_eq!(found.map(|e| e.name), Some("eval-1".to_owned()));

        assert!(state.find_matching(TOOLS_LIST, DEFAULT_NAMESPACE).is_none());
    }

    #[test]
    fn list_evaluators_reflects_seeded_snapshot() {
        let state = EvaluatorState::new();
        assert!(state.list_evaluators().is_empty());
        state.load_evaluators(vec![test_evaluator("a"), test_evaluator("b")]);
        assert_eq!(state.list_evaluators().len(), 2);
    }
}
