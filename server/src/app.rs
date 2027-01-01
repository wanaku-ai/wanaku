//! Production runtime graph assembly.
//!
//! [`App::build`] connects the registry, credential broker, features, filter
//! registry, and listener pipelines. The binary and the server tests call the
//! same function. The binary resolves the startup settings and runtime
//! resources first, and registers the listeners and background services
//! after assembly.

use std::path::PathBuf;
use std::sync::Arc;

use praxis_core::config::Config;
use praxis_protocol::ListenerPipelines;
use tracing::info;

use wanaku_infra::audit::InMemoryAuditStore;
use wanaku_infra::credentials::{CredentialAuditSink, CredentialBroker};
use wanaku_infra::metrics::MetricsStore;
use wanaku_infra::registry::{BindingWrite, RuntimeRegistry};
use wanaku_types::audit::{AuditHandle, AuditPersistence};
use wanaku_types::credentials::CredentialBinding;
use wanaku_types::feature::Feature;
use wanaku_types::governance::GovernanceConfig;
use wanaku_types::identity::TrustedProxyAdapter;
use wanaku_types::persistence::PersistenceBackend;
use wanaku_types::registry::{ForwardEntry, ForwardRegistry, NamespaceEntry};

use crate::management::WanakuManagementService;
use crate::pipelines::{PipelineDeps, PraxisContext, resolve_pipelines};

/// Startup settings that the startup adapter resolved before assembly.
pub struct AppSettings<'a> {
    /// Praxis pipeline configuration, with environment overrides applied.
    pub pipeline: &'a Config,
    /// Parsed Wanaku bootstrap configuration, if a file was present.
    pub wanaku_config: Option<&'a serde_yaml::Value>,
    /// Validated governance posture configuration.
    pub governance: GovernanceConfig,
    /// Adapter that builds the request identity, when one is configured.
    pub identity: Option<TrustedProxyAdapter>,
    /// Directory that contains the UI plugin subdirectories.
    pub plugins_dir: Option<PathBuf>,
}

/// Optional persistence backends. `None` keeps the state in memory only.
#[derive(Default)]
pub struct AppPersistence {
    pub plugins: Option<Arc<dyn wanaku_feature_plugins::persistence::PluginConfigPersistence>>,
    /// Local WASM tool-handler binding snapshot.
    pub tool_handlers: Option<PathBuf>,
    /// Registry persistence (tools, resources, prompts, namespaces, forwards).
    pub registry: Option<Arc<dyn PersistenceBackend>>,
    /// Audit event persistence.
    pub audit: Option<Arc<dyn AuditPersistence>>,
    /// Action-policy revision persistence.
    pub action_policy:
        Option<Arc<dyn wanaku_feature_action_policy::revision_persistence::RevisionPersistence>>,
    /// Evaluator revision persistence.
    pub evaluator:
        Option<Arc<dyn wanaku_feature_evaluator::revision_persistence::RevisionPersistence>>,
}

/// Runtime resources that the startup adapter constructed before assembly.
pub struct AppResources {
    /// Persistence backends.
    pub persistence: AppPersistence,
    /// Shared credential broker with its configured resolvers.
    pub broker: Arc<CredentialBroker>,
}

/// The assembled application state.
///
/// The management service and the listener pipelines share the same
/// registry, broker, policy, evaluator, and audit state.
pub struct App {
    /// Shared Wanaku registry.
    pub registry: RuntimeRegistry,
    /// Shared credential broker.
    pub broker: Arc<CredentialBroker>,
    /// Credential audit sink that writes into the shared audit store.
    pub audit_sink: Arc<dyn CredentialAuditSink>,
    /// Shared audit store.
    pub audit_store: InMemoryAuditStore,
    /// Health-check registry for the configured clusters.
    pub health_registry: praxis_core::health::HealthRegistry,
    /// Key-value store registry for filter state.
    pub kv_stores: praxis_core::kv::KvStoreRegistry,
    /// Filter pipelines for each configured listener.
    pub pipelines: ListenerPipelines,
    /// Management API service. It owns the feature set.
    pub management: WanakuManagementService,
}

impl App {
    /// Assemble the production runtime graph.
    ///
    /// The function loads the bootstrap configuration into the registry and
    /// the features. When the registry holds forwards, from the bootstrap
    /// configuration or from persistence, the function runs forward discovery
    /// on a temporary runtime. Do not call it from inside an async runtime when
    /// the registry holds forwards.
    ///
    /// # Errors
    ///
    /// Returns an error when the bootstrap configuration has an unknown key,
    /// when a feature rejects the startup configuration, or when pipeline
    /// construction fails.
    pub fn build(settings: &AppSettings<'_>, resources: AppResources) -> Result<Self, String> {
        Self::build_with_filters(settings, resources, |_| {})
    }

    /// Assemble the runtime with additional filters registered by an embedding integration.
    ///
    /// Configure the registered filters in the pipeline like the built-in filters.
    ///
    /// # Errors
    ///
    /// Returns the same configuration and assembly errors as [`Self::build`].
    pub fn build_with_filters(
        settings: &AppSettings<'_>,
        resources: AppResources,
        register: impl FnOnce(&mut praxis_filter::FilterRegistry),
    ) -> Result<Self, String> {
        if let Some(config) = settings.wanaku_config {
            crate::config_keys::reject_unknown_keys(config)?;
        }
        let AppResources {
            persistence,
            broker,
        } = resources;
        let core = build_core(settings, persistence, &broker)?;
        let filter_registry = build_filter_registry(&core.features, register);
        let (health_registry, kv_stores, pipelines) =
            build_pipelines(settings, &filter_registry, &core, &broker)?;

        let management = WanakuManagementService::new(
            core.registry.clone(),
            broker.clone(),
            Some(core.audit_sink.clone()),
            core.features,
        )
        .with_identity(core.identity);

        Ok(Self {
            registry: core.registry,
            broker,
            audit_sink: core.audit_sink,
            audit_store: core.audit_store,
            health_registry,
            kv_stores,
            pipelines,
            management,
        })
    }
}

/// The registry, the audit trail, and the configured features.
struct CoreRuntime {
    registry: RuntimeRegistry,
    audit_store: InMemoryAuditStore,
    audit_sink: Arc<dyn CredentialAuditSink>,
    features: Vec<Box<dyn Feature>>,
    identity: Option<Arc<TrustedProxyAdapter>>,
}

fn build_core(
    settings: &AppSettings<'_>,
    mut persistence: AppPersistence,
    broker: &Arc<CredentialBroker>,
) -> Result<CoreRuntime, String> {
    let registry = build_registry(persistence.registry.take())?;
    // Paired with InterceptFeature: adds x-request-id to tool schemas for conversation tracking
    registry.enable_request_id_injection();

    let metrics_store = MetricsStore::new();
    let audit = build_audit(
        &metrics_store,
        settings.wanaku_config,
        persistence.audit.take(),
    );
    let audit_store = audit.store();
    let audit_sink = audit.credential_audit_sink();
    let identity = settings
        .identity
        .clone()
        .map(|adapter| Arc::new(adapter.with_redactor(audit.redactor())));
    let features = build_features(audit, &metrics_store, settings, &registry, persistence)?;

    let core = CoreRuntime {
        registry,
        audit_store,
        audit_sink,
        features,
        identity,
    };
    configure_features(settings.wanaku_config, &core, broker)?;
    Ok(core)
}

/// Load the bootstrap configuration, then let each feature validate it.
fn configure_features(
    wanaku_config: Option<&serde_yaml::Value>,
    core: &CoreRuntime,
    broker: &Arc<CredentialBroker>,
) -> Result<(), String> {
    load_config(
        wanaku_config,
        &core.registry,
        broker,
        Some(core.audit_sink.clone()),
        &core.features,
    )?;
    for feature in &core.features {
        feature.validate_startup()?;
    }
    Ok(())
}

fn build_filter_registry(
    features: &[Box<dyn Feature>],
    register: impl FnOnce(&mut praxis_filter::FilterRegistry),
) -> praxis_filter::FilterRegistry {
    let mut filter_registry = crate::build_full_registry();
    for feature in features {
        feature.register_filters(&mut filter_registry);
    }
    register(&mut filter_registry);
    filter_registry
}

fn build_pipelines(
    settings: &AppSettings<'_>,
    filter_registry: &praxis_filter::FilterRegistry,
    core: &CoreRuntime,
    broker: &Arc<CredentialBroker>,
) -> Result<
    (
        praxis_core::health::HealthRegistry,
        praxis_core::kv::KvStoreRegistry,
        ListenerPipelines,
    ),
    String,
> {
    let health_registry = praxis_core::health::build_health_registry(&settings.pipeline.clusters);
    let kv_stores = praxis_core::kv::KvStoreRegistry::new();
    info!("building wanaku pipelines");
    let pipelines = resolve_pipelines(
        settings.pipeline,
        &PipelineDeps::new(
            PraxisContext {
                filters: filter_registry,
                health: &health_registry,
                kv_stores: &kv_stores,
            },
            &core.registry,
            &settings.governance,
            broker,
            &core.features,
        )
        .with_identity(core.identity.clone()),
    )
    .map_err(|error| error.to_string())?;
    Ok((health_registry, kv_stores, pipelines))
}

fn build_registry(backend: Option<Arc<dyn PersistenceBackend>>) -> Result<RuntimeRegistry, String> {
    match backend {
        Some(backend) => {
            info!("registry persistence enabled");
            let registry = RuntimeRegistry::with_persistence(backend);
            registry.load_persisted()?;
            Ok(registry)
        }
        None => Ok(RuntimeRegistry::new()),
    }
}

/// Build the feature set around the shared audit feature.
///
/// The action-policy, evaluator, and simulation features share policy,
/// evaluator, and audit state here.
fn build_features(
    audit: wanaku_feature_audit::AuditFeature,
    metrics_store: &MetricsStore,
    settings: &AppSettings<'_>,
    registry: &RuntimeRegistry,
    persistence: AppPersistence,
) -> Result<Vec<Box<dyn Feature>>, String> {
    let action_policy = build_action_policy(persistence.action_policy);
    let evaluator = build_evaluator(
        metrics_store,
        audit.audit_handle(),
        &settings.governance,
        persistence.evaluator,
    );
    let simulation = build_simulation(&action_policy, &evaluator, registry, settings, &audit);
    let handlers = build_tool_handlers(registry, persistence.tool_handlers)?;

    let plugins = wanaku_feature_plugins::PluginsFeature::new(settings.plugins_dir.clone());
    let plugins = match persistence.plugins {
        Some(backend) => plugins.with_persistence(backend),
        None => plugins,
    };

    Ok(vec![
        Box::new(crate::conversation_trace::ConversationTraceFeature::from_env()),
        Box::new(audit),
        Box::new(wanaku_feature_metrics::MetricsFeature::new(
            metrics_store.clone(),
        )),
        Box::new(wanaku_feature_intercept::InterceptFeature::new()),
        Box::new(wanaku_feature_mcp_metadata::McpMetadataFeature::new()),
        Box::new(action_policy),
        Box::new(evaluator),
        Box::new(simulation),
        Box::new(handlers),
        Box::new(plugins),
    ])
}

/// The simulation feature shares the policy, evaluator, and audit state.
fn build_simulation(
    action_policy: &wanaku_feature_action_policy::ActionPolicyFeature,
    evaluator: &wanaku_feature_evaluator::EvaluatorFeature,
    registry: &RuntimeRegistry,
    settings: &AppSettings<'_>,
    audit: &wanaku_feature_audit::AuditFeature,
) -> wanaku_feature_simulation::SimulationFeature {
    wanaku_feature_simulation::SimulationFeature::new(wanaku_feature_simulation::SimulationDeps {
        policy: action_policy.state(),
        evaluators: evaluator.state(),
        registry: registry.clone(),
        governance: settings.governance.clone(),
        audit: audit.audit_handle(),
    })
}

fn build_tool_handlers(
    registry: &RuntimeRegistry,
    path: Option<PathBuf>,
) -> Result<wanaku_feature_tool_handler::ToolHandlerFeature, String> {
    let handlers = wanaku_feature_tool_handler::ToolHandlerFeature::new(registry.clone());
    match path {
        Some(path) => handlers.with_persistence(path),
        None => Ok(handlers),
    }
}

fn build_audit(
    metrics_store: &MetricsStore,
    wanaku_config: Option<&serde_yaml::Value>,
    backend: Option<Arc<dyn AuditPersistence>>,
) -> wanaku_feature_audit::AuditFeature {
    if backend.is_some() {
        info!("audit persistence enabled");
    }
    wanaku_feature_audit::AuditFeature::new(wanaku_feature_audit::AuditDeps {
        config_root: wanaku_config,
        persistence: backend,
        failure_observer: Some(Arc::new(metrics_store.clone())),
    })
}

fn build_action_policy(
    backend: Option<
        Arc<dyn wanaku_feature_action_policy::revision_persistence::RevisionPersistence>,
    >,
) -> wanaku_feature_action_policy::ActionPolicyFeature {
    let action_policy = wanaku_feature_action_policy::ActionPolicyFeature::new();
    match backend {
        Some(backend) => {
            info!("action policy revision persistence enabled");
            action_policy.with_revision_persistence(backend)
        }
        None => action_policy,
    }
}

fn build_evaluator(
    metrics_store: &MetricsStore,
    audit: AuditHandle,
    governance: &GovernanceConfig,
    backend: Option<Arc<dyn wanaku_feature_evaluator::revision_persistence::RevisionPersistence>>,
) -> wanaku_feature_evaluator::EvaluatorFeature {
    let evaluator = wanaku_feature_evaluator::EvaluatorFeature::new()
        .with_metrics(metrics_store.clone())
        .with_audit(audit)
        .with_governance(governance.clone());
    match backend {
        Some(backend) => {
            info!("evaluator revision persistence enabled");
            evaluator.with_revision_persistence(backend)
        }
        None => evaluator,
    }
}

fn load_config(
    wanaku_config: Option<&serde_yaml::Value>,
    wanaku_registry: &RuntimeRegistry,
    broker: &Arc<CredentialBroker>,
    audit_sink: Option<Arc<dyn CredentialAuditSink>>,
    features: &[Box<dyn Feature>],
) -> Result<(), String> {
    if let Some(yaml) = wanaku_config {
        load_core_config(yaml, wanaku_registry)?;
    }
    discover_forwards(wanaku_registry, broker, audit_sink)?;
    let empty = serde_yaml::Value::Mapping(serde_yaml::Mapping::new());
    for feature in features {
        feature.load_yaml_config(wanaku_config.unwrap_or(&empty));
        feature.load_env_config();
    }
    Ok(())
}

fn load_core_config(config: &serde_yaml::Value, registry: &RuntimeRegistry) -> Result<(), String> {
    let namespaces = load_namespace_definitions(config, registry)?;
    load_forward_definitions(config, registry, &namespaces)?;

    for namespace in namespaces.into_iter().filter(NamespaceEntry::is_virtual) {
        registry.try_register_namespace(namespace)?;
    }

    // Credential bindings are authored here, alongside the forwards that own
    // them. A binding must be registered before discovery runs, because a
    // forward that references a discovery binding fails closed when the binding
    // is absent.
    load_bindings(config, registry);
    crate::connector_config::validate(config, registry)
}

/// Discover every registered forward: the static forwards from `wanaku.yaml`
/// and the forwards restored from persistence. Wanaku does not persist
/// discovered entries, so each forward gets its inventory from its upstream.
/// The discoveries run concurrently, so startup waits for the slowest
/// upstream, not for the sum of their timeouts.
fn discover_forwards(
    registry: &RuntimeRegistry,
    broker: &Arc<CredentialBroker>,
    audit_sink: Option<Arc<dyn CredentialAuditSink>>,
) -> Result<(), String> {
    registry.remove_orphaned_forward_entries();
    let forwards = registry.list_forwards();
    if forwards.is_empty() {
        return Ok(());
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("failed to create runtime for forward discovery: {e}"))?;
    rt.block_on(async {
        let mut discoveries = tokio::task::JoinSet::new();
        for fwd in forwards {
            info!(forward = %fwd.name, "discovering from forward");
            let (registry, broker, audit_sink) =
                (registry.clone(), broker.clone(), audit_sink.clone());
            discoveries.spawn(async move {
                crate::management::discover_and_update_forward(
                    &registry,
                    &broker,
                    audit_sink.as_deref(),
                    &fwd,
                )
                .await;
            });
        }
        while discoveries.join_next().await.is_some() {}
    });
    Ok(())
}

fn load_namespace_definitions(
    config: &serde_yaml::Value,
    registry: &RuntimeRegistry,
) -> Result<Vec<NamespaceEntry>, String> {
    let namespaces = config
        .get("namespaces")
        .map(|value| serde_yaml::from_value::<Vec<NamespaceEntry>>(value.clone()))
        .transpose()
        .map_err(|error| format!("invalid namespaces configuration: {error}"))?
        .unwrap_or_default();
    let mut names = std::collections::HashSet::new();
    for namespace in &namespaces {
        if !names.insert(&namespace.name) {
            return Err(format!(
                "duplicate configured namespace: {}",
                namespace.name
            ));
        }
        if !namespace.is_virtual() {
            registry.try_register_namespace(namespace.clone())?;
        }
    }
    Ok(namespaces)
}

fn load_forward_definitions(
    config: &serde_yaml::Value,
    registry: &RuntimeRegistry,
    namespaces: &[NamespaceEntry],
) -> Result<(), String> {
    if let Some(fwd_list) = config.get("forwards").and_then(|f| f.as_sequence()) {
        for fwd_value in fwd_list {
            match serde_yaml::from_value::<ForwardEntry>(fwd_value.clone()) {
                Ok(mut fwd) => {
                    fwd.available = false;
                    fwd.is_static = true;
                    info!(forward = %fwd.name, "registered forward from config");
                    let namespace = fwd
                        .namespace
                        .as_deref()
                        .unwrap_or(wanaku_types::registry::DEFAULT_NAMESPACE);
                    if namespaces
                        .iter()
                        .any(|entry| entry.name == namespace && entry.is_virtual())
                    {
                        return Err(format!("virtual namespace {namespace} cannot own forwards"));
                    }
                    registry.try_register_forward(fwd)?;
                }
                Err(e) => {
                    tracing::warn!(error = %e, "failed to deserialize forward entry from config");
                }
            }
        }
    }
    Ok(())
}

/// Register the credential bindings declared under the top-level `bindings`
/// key of the wanaku configuration.
///
/// Each entry deserializes into a [`CredentialBinding`] and is validated before
/// registration. Malformed or invalid bindings are logged and skipped so a
/// single bad entry does not stop the rest of the configuration from loading.
fn load_bindings(config: &serde_yaml::Value, registry: &RuntimeRegistry) {
    let Some(binding_list) = config.get("bindings").and_then(|b| b.as_sequence()) else {
        return;
    };
    for binding_value in binding_list {
        match serde_yaml::from_value::<CredentialBinding>(binding_value.clone()) {
            Ok(mut binding) => {
                if binding.normalize_and_validate().is_err() {
                    tracing::warn!(
                        binding_id = %binding.id,
                        "skipping invalid credential binding from config"
                    );
                    continue;
                }
                let id = binding.id.clone();
                match registry.save_binding(binding, BindingWrite::Upsert) {
                    Ok(stored) => info!(
                        binding_id = %stored.id,
                        forward_id = %stored.forward_id,
                        "registered credential binding from config"
                    ),
                    Err(error) => {
                        tracing::warn!(binding_id = %id, %error, "could not register binding from config")
                    }
                }
            }
            Err(_) => {
                tracing::warn!("failed to deserialize credential binding from config");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::load_bindings;
    use wanaku_infra::registry::RuntimeRegistry;
    use wanaku_types::registry::BindingRegistry;

    #[test]
    fn namespace_bootstrap_loads_concrete_before_virtual_and_rejects_invalid_graphs()
    -> Result<(), Box<dyn std::error::Error>> {
        use wanaku_types::registry::NamespaceRegistry;
        let registry = RuntimeRegistry::new();
        let config = serde_yaml::from_str(
            "namespaces:\n  - name: integration\n    targets: [kafka]\n  - name: kafka\n",
        )?;
        super::load_core_config(&config, &registry)?;
        assert!(registry.resolve_virtual_member("integration", "kafka"));
        assert!(
            registry
                .get_namespace("kafka")
                .is_some_and(|entry| !entry.is_virtual())
        );
        for yaml in [
            "namespaces: [{name: integration, members: [missing]}]",
            "namespaces: [{name: integration, members: [nested]}, {name: nested, members: []}]",
            "namespaces: [{name: integration, members: []}]\nforwards: [{name: f, address: 'http://backend/mcp', namespace: integration}]",
            "namespaces: [{name: kafka}, {name: kafka}]",
        ] {
            let registry = RuntimeRegistry::new();
            let config = serde_yaml::from_str(yaml)?;
            assert!(super::load_core_config(&config, &registry).is_err());
        }
        Ok(())
    }

    #[test]
    fn load_bindings_registers_valid_binding_and_normalizes_origin() {
        // The origin omits the explicit port on purpose: the loader must
        // normalize it to the exact form the broker compares against.
        let config: serde_yaml::Value = serde_yaml::from_str(
            r#"
bindings:
  - id: my-binding
    forwardId: my-forward
    origin: "https://api.example.com"
    mechanism:
      type: bearer
    secretRefs:
      - "env:API_TOKEN"
    allowedPurposes:
      - discovery
"#,
        )
        .unwrap();
        let registry = RuntimeRegistry::new();

        load_bindings(&config, &registry);

        let binding = registry.get_binding("my-binding").unwrap();
        assert_eq!(binding.forward_id, "my-forward");
        assert_eq!(binding.secret_refs[0].scheme(), "env");
        assert_eq!(binding.origin.as_str(), "https://api.example.com:443");
    }

    const B1_BINDING: &str = r"
bindings:
  - id: b1
    forward_id: upstream
    origin: https://example.com
    mechanism: { type: bearer }
    secret_refs: [env:CONFIG_TOKEN]
    allowed_purposes: [discovery]
";

    /// First start: load `b1` from the configuration, then persist a runtime
    /// update of its secret references. Returns the original and the update.
    fn persist_runtime_update(
        backend: &std::sync::Arc<wanaku_infra::persistence::FilePersistence>,
        config: &serde_yaml::Value,
    ) -> Result<(super::CredentialBinding, super::CredentialBinding), Box<dyn std::error::Error>>
    {
        use wanaku_infra::registry::BindingWrite;

        let registry = super::build_registry(Some(backend.clone()))?;
        load_bindings(config, &registry);
        let original = registry
            .get_binding("b1")
            .ok_or("missing startup binding")?;
        let mut update = original.clone();
        update.secret_refs = vec!["env:RUNTIME_TOKEN".to_owned().try_into()?];
        let updated = registry.save_binding(update, BindingWrite::Update)?;
        registry.flush_persistence(std::time::Duration::from_secs(5))?;
        Ok((original, updated))
    }

    /// Third start: the deleted id stays deleted until the configuration loads it again.
    fn assert_deleted_id_is_restored(
        backend: std::sync::Arc<wanaku_infra::persistence::FilePersistence>,
        config: &serde_yaml::Value,
        original: &super::CredentialBinding,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let registry = super::build_registry(Some(backend))?;
        load_bindings(&serde_yaml::Value::Null, &registry);
        assert!(registry.get_binding("b1").is_none());
        load_bindings(config, &registry);
        let recreated = registry
            .get_binding("b1")
            .ok_or("missing recreated binding")?;
        assert_eq!(recreated.secret_refs, original.secret_refs);
        Ok(())
    }

    #[test]
    fn startup_config_overlays_persisted_binding_updates_and_restores_deleted_ids()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;
        use std::time::Duration;

        use wanaku_infra::persistence::FilePersistence;

        let dir = tempfile::tempdir()?;
        let backend = Arc::new(FilePersistence::new(dir.path().join("registry.json")));
        let config = serde_yaml::from_str(B1_BINDING)?;
        let (original, updated) = persist_runtime_update(&backend, &config)?;

        let registry = super::build_registry(Some(backend.clone()))?;
        load_bindings(&serde_yaml::Value::Null, &registry);
        let restored = registry
            .get_binding("b1")
            .ok_or("missing persisted binding")?;
        assert_eq!(restored.revision, updated.revision);
        assert_eq!(restored.secret_refs, updated.secret_refs);
        assert_ne!(restored.cache_generation, updated.cache_generation);
        load_bindings(&config, &registry);
        let overlaid = registry
            .get_binding("b1")
            .ok_or("missing overlaid binding")?;
        assert_eq!(overlaid.secret_refs, original.secret_refs);
        assert!(overlaid.revision > updated.revision);
        load_bindings(&config, &registry);
        assert_eq!(registry.get_binding("b1"), Some(overlaid));

        assert!(registry.delete_binding("b1")?);
        registry.flush_persistence(Duration::from_secs(5))?;
        drop(registry);

        assert_deleted_id_is_restored(backend, &config, &original)
    }

    #[test]
    fn load_bindings_skips_binding_with_invalid_origin() {
        let config: serde_yaml::Value = serde_yaml::from_str(
            r#"
bindings:
  - id: bad-origin
    forwardId: my-forward
    origin: "not-a-url"
    mechanism:
      type: bearer
    secretRefs:
      - "env:API_TOKEN"
    allowedPurposes:
      - discovery
"#,
        )
        .unwrap();
        let registry = RuntimeRegistry::new();

        load_bindings(&config, &registry);

        assert!(registry.get_binding("bad-origin").is_none());
        assert_eq!(registry.binding_count(), 0);
    }

    #[test]
    fn load_bindings_skips_invalid_binding() {
        // Basic auth requires two secret references; a single one is invalid.
        let config: serde_yaml::Value = serde_yaml::from_str(
            r#"
bindings:
  - id: bad-binding
    forwardId: my-forward
    origin: "https://api.example.com:443"
    mechanism:
      type: basic
    secretRefs:
      - "env:ONLY_ONE"
    allowedPurposes:
      - invocation
"#,
        )
        .unwrap();
        let registry = RuntimeRegistry::new();

        load_bindings(&config, &registry);

        assert!(registry.get_binding("bad-binding").is_none());
        assert_eq!(registry.binding_count(), 0);
    }

    #[test]
    fn load_bindings_is_noop_without_bindings_key() {
        let config: serde_yaml::Value = serde_yaml::from_str("forwards: []").unwrap();
        let registry = RuntimeRegistry::new();

        load_bindings(&config, &registry);

        assert_eq!(registry.binding_count(), 0);
    }
}

#[cfg(test)]
mod forward_inventory_tests;
