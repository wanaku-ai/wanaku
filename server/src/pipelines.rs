use std::collections::HashMap;
use std::sync::Arc;

use praxis_core::config::{Config, ProtocolKind};
use praxis_filter::{FilterPipeline, FilterRegistry, PipelineExtension, RequestExtensions};
use praxis_protocol::ListenerPipelines;
use tracing::info;

use wanaku_filters::identity::{IDENTITY_FILTER, IdentityFilterConfig};
use wanaku_infra::credentials::CredentialBroker;
use wanaku_infra::mcp_client::{McpInvoker, RmcpInvoker};
use wanaku_infra::registry::RuntimeRegistry;
use wanaku_types::feature::Feature;
use wanaku_types::governance::GovernanceConfig;
use wanaku_types::identity::{MANAGEMENT_LISTENER, TrustedProxyAdapter};

/// Dependencies needed to build filter pipelines for all listeners.
///
/// Groups the Praxis infrastructure registries and Wanaku-specific
/// extensions so that [`resolve_pipelines`] receives a single context
/// instead of many individual references.
pub struct PipelineDeps<'a> {
    /// Praxis filter, health-check, and key-value registries.
    pub praxis_context: PraxisContext<'a>,
    /// Wanaku in-memory registry (tools, resources, prompts, namespaces, forwards).
    pub wanaku_registry: &'a RuntimeRegistry,
    /// Immutable governance posture configuration.
    pub governance: &'a GovernanceConfig,
    /// Shared just-in-time credential broker (shared cache across requests).
    pub broker: &'a Arc<CredentialBroker>,
    /// Wanaku feature crates that provide pipeline extensions and filters.
    pub features: &'a [Box<dyn Feature>],
    /// Adapter that builds the request identity, when one is configured.
    pub identity: Option<Arc<TrustedProxyAdapter>>,
}

/// The Praxis registries that every listener pipeline shares.
pub struct PraxisContext<'a> {
    /// Praxis filter registry (all registered HTTP filters).
    pub filters: &'a FilterRegistry,
    /// Health-check registry for liveness/readiness probes.
    pub health: &'a praxis_core::health::HealthRegistry,
    /// Key-value store registry for filter state.
    pub kv_stores: &'a praxis_core::kv::KvStoreRegistry,
}

impl<'a> PipelineDeps<'a> {
    /// Creates pipeline dependencies from all required registries and features.
    #[must_use]
    pub const fn new(
        praxis_context: PraxisContext<'a>,
        wanaku_registry: &'a RuntimeRegistry,
        governance: &'a GovernanceConfig,
        broker: &'a Arc<CredentialBroker>,
        features: &'a [Box<dyn Feature>],
    ) -> Self {
        Self {
            praxis_context,
            wanaku_registry,
            governance,
            broker,
            features,
            identity: None,
        }
    }

    /// Attach the configured request identity adapter.
    #[must_use]
    pub fn with_identity(mut self, identity: Option<Arc<TrustedProxyAdapter>>) -> Self {
        self.identity = identity;
        self
    }
}

struct IdentityExtension {
    adapter: Arc<TrustedProxyAdapter>,
}

impl PipelineExtension for IdentityExtension {
    fn prepare(&self, extensions: &mut RequestExtensions) {
        extensions.insert(Arc::clone(&self.adapter));
    }
}

struct RegistryExtension {
    registry: RuntimeRegistry,
}

struct BrokerExtension {
    broker: Arc<CredentialBroker>,
}

impl PipelineExtension for BrokerExtension {
    fn prepare(&self, extensions: &mut RequestExtensions) {
        extensions.insert(self.broker.clone());
    }
}

/// Supplies the production rmcp adapter that the forwarding filters use to
/// reach upstream MCP servers.
struct InvokerExtension {
    invoker: Arc<dyn McpInvoker>,
}

impl PipelineExtension for InvokerExtension {
    fn prepare(&self, extensions: &mut RequestExtensions) {
        extensions.insert(Arc::clone(&self.invoker));
    }
}

struct GovernanceExtension {
    config: GovernanceConfig,
}

impl PipelineExtension for GovernanceExtension {
    fn prepare(&self, extensions: &mut RequestExtensions) {
        extensions.insert(self.config.clone());
    }
}

impl PipelineExtension for RegistryExtension {
    fn prepare(&self, extensions: &mut RequestExtensions) {
        extensions.insert(self.registry.clone());
    }
}

/// Build filter pipelines for all listeners, injecting wanaku extensions.
///
/// # Errors
///
/// Returns an error if pipeline construction fails.
pub fn resolve_pipelines(
    config: &Config,
    deps: &PipelineDeps<'_>,
) -> Result<ListenerPipelines, Box<dyn std::error::Error + Send + Sync>> {
    let chains: HashMap<&str, &[_]> = config
        .filter_chains
        .iter()
        .map(|c| (c.name.as_str(), c.filters.as_slice()))
        .collect();

    if let Some(identity) = &deps.identity {
        check_required_listeners(config, identity)?;
    }

    let mut pipelines = HashMap::with_capacity(config.listeners.len());

    for listener in &config.listeners {
        let mut pipeline = build_listener_pipeline(config, listener, &chains, deps)?;

        info!(listener = %listener.name, "built wanaku pipeline");
        let registry = deps.wanaku_registry.clone();
        let pipeline = Arc::new_cyclic(move |weak| {
            pipeline.add_pipeline_extension(Box::new(crate::wasm::HostExtension {
                pipeline: weak.clone(),
                registry,
            }));
            pipeline
        });
        pipelines.insert(listener.name.clone(), pipeline);
    }

    Ok(ListenerPipelines::new(pipelines))
}

/// Build the pipeline of one listener with the body limits, the insecure
/// options, and the wanaku extensions.
fn build_listener_pipeline(
    config: &Config,
    listener: &praxis_core::config::Listener,
    chains: &HashMap<&str, &[praxis_filter::FilterEntry]>,
    deps: &PipelineDeps<'_>,
) -> Result<FilterPipeline, Box<dyn std::error::Error + Send + Sync>> {
    let mut entries = listener_entries(listener, chains)?;
    if listener.protocol == ProtocolKind::Http {
        entries.insert(0, identity_entry(listener, &entries, deps)?);
    }

    let mut pipeline = FilterPipeline::build_with_chains(
        &mut entries,
        deps.praxis_context.filters,
        chains,
        &config.insecure_options,
        &config.clusters,
    )?;

    pipeline.apply_body_limits(
        config.body_limits.max_request_bytes,
        config.body_limits.max_response_bytes,
        config.insecure_options.allow_unbounded_body,
    )?;

    add_wanaku_extensions(&mut pipeline, deps);

    pipeline.apply_insecure_options(&config.insecure_options);
    pipeline.set_allow_private_upstreams(config.insecure_options.allow_private_upstreams);
    Ok(pipeline)
}

/// A misspelled name would leave a listener open, so it stops startup.
fn check_required_listeners(config: &Config, identity: &TrustedProxyAdapter) -> Result<(), String> {
    let known = |name: &str| {
        name == MANAGEMENT_LISTENER
            || config
                .listeners
                .iter()
                .any(|listener| listener.protocol == ProtocolKind::Http && listener.name == name)
    };
    match identity
        .required_listeners()
        .iter()
        .find(|name| !known(name))
    {
        Some(name) => Err(format!(
            "identity.required_listeners: unknown HTTP listener '{name}'"
        )),
        None => Ok(()),
    }
}

/// The identity filter entry that the server puts first on an HTTP listener.
/// A custom pipeline cannot omit it.
fn identity_entry(
    listener: &praxis_core::config::Listener,
    entries: &[praxis_filter::FilterEntry],
    deps: &PipelineDeps<'_>,
) -> Result<praxis_filter::FilterEntry, serde_yaml::Error> {
    let mut entry = serde_yaml::to_value(IdentityFilterConfig {
        required: deps
            .identity
            .as_ref()
            .is_some_and(|identity| identity.requires(&listener.name)),
        oauth_routes: entries
            .iter()
            .any(|entry| entry.filter_type == "wanaku_well_known"),
    })?;
    entry["filter"] = IDENTITY_FILTER.into();
    serde_yaml::from_value(entry)
}

/// The filter entries of every chain that the listener names, in order.
fn listener_entries(
    listener: &praxis_core::config::Listener,
    chains: &HashMap<&str, &[praxis_filter::FilterEntry]>,
) -> Result<Vec<praxis_filter::FilterEntry>, String> {
    let mut entries = Vec::new();
    for chain_name in &listener.filter_chains {
        let chain_filters = chains.get(chain_name.as_str()).ok_or_else(|| {
            format!(
                "unknown chain '{}' for listener '{}'",
                chain_name, listener.name
            )
        })?;
        entries.extend_from_slice(chain_filters);
    }
    Ok(entries)
}

/// Add the shared health, KV, registry, governance, broker, invoker, and
/// feature extensions.
fn add_wanaku_extensions(pipeline: &mut FilterPipeline, deps: &PipelineDeps<'_>) {
    if !deps.praxis_context.health.is_empty() {
        pipeline.set_health_registry(Arc::clone(deps.praxis_context.health));
    }

    if !deps.praxis_context.kv_stores.is_empty() {
        pipeline.set_kv_stores(deps.praxis_context.kv_stores.clone());
    }

    pipeline.add_pipeline_extension(Box::new(RegistryExtension {
        registry: deps.wanaku_registry.clone(),
    }));
    if let Some(adapter) = &deps.identity {
        pipeline.add_pipeline_extension(Box::new(IdentityExtension {
            adapter: Arc::clone(adapter),
        }));
    }
    pipeline.add_pipeline_extension(Box::new(GovernanceExtension {
        config: deps.governance.clone(),
    }));
    pipeline.add_pipeline_extension(Box::new(BrokerExtension {
        broker: deps.broker.clone(),
    }));
    pipeline.add_pipeline_extension(Box::new(InvokerExtension {
        invoker: Arc::new(RmcpInvoker),
    }));

    for feature in deps.features {
        for ext in feature.pipeline_extensions() {
            pipeline.add_pipeline_extension(ext);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wanaku_types::credentials::ResolverRegistry;

    #[test]
    fn invoker_extension_supplies_the_mcp_invoker() {
        let extension = InvokerExtension {
            invoker: Arc::new(RmcpInvoker),
        };
        let mut extensions = RequestExtensions::default();
        extension.prepare(&mut extensions);
        assert!(extensions.get::<Arc<dyn McpInvoker>>().is_some());
    }

    /// An `a2a` and an `mcp` listener with the private upstream option.
    fn private_upstream_config(allow_private_upstreams: bool) -> Config {
        serde_yaml::from_str(
            &format!(
                "insecure_options:\n  allow_private_upstreams: {allow_private_upstreams}\nlisteners:\n  - name: a2a\n    address: '127.0.0.1:8084'\n  - name: mcp\n    address: '127.0.0.1:8081'\n"
            ),
        )
        .expect("valid pipeline configuration")
    }

    #[test]
    fn resolved_pipelines_apply_private_upstream_option() {
        let filter_registry = crate::build_full_registry();
        let health_registry = praxis_core::health::build_health_registry(&[]);
        let kv_stores = praxis_core::kv::KvStoreRegistry::new();
        let registry = RuntimeRegistry::new();
        let governance = GovernanceConfig::default();
        let broker = Arc::new(CredentialBroker::new(ResolverRegistry::new()));

        for allow_private_upstreams in [false, true] {
            let config = private_upstream_config(allow_private_upstreams);
            let praxis_context = PraxisContext {
                filters: &filter_registry,
                health: &health_registry,
                kv_stores: &kv_stores,
            };
            let deps = PipelineDeps::new(praxis_context, &registry, &governance, &broker, &[]);
            let pipelines = resolve_pipelines(&config, &deps).expect("pipelines resolve");

            for listener in ["a2a", "mcp"] {
                let pipeline = pipelines.get(listener).expect("listener pipeline").load();
                assert_eq!(
                    pipeline.allow_private_upstreams(),
                    allow_private_upstreams,
                    "private upstream option for {listener}"
                );
            }
        }
    }
}
