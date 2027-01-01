#![deny(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod api;
pub mod catalog;
mod handlers;
pub mod installer;
pub mod manifest;
pub mod persistence;
mod routes;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use http::{Response, StatusCode};
use praxis_filter::{FilterRegistry, PipelineExtension};
use wanaku_types::feature::{Feature, HttpContext};
use wanaku_types::http_response::json_err;
use wanaku_types::persistence::PersistenceError;

use crate::manifest::PluginManifest;
use crate::persistence::PluginConfigPersistence;
use crate::routes::{PluginRoute, resolve_plugin_route};

/// One entry of the `plugins` section of `wanaku.yaml`.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct PluginConfig {
    pub id: String,
    #[serde(default)]
    pub services: HashMap<String, PluginServiceConfig>,
}

/// A plugin service mapping in `wanaku.yaml`.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct PluginServiceConfig {
    pub target: String,
}

pub struct PluginsFeature {
    plugins_path: Option<PathBuf>,
    manifests: RwLock<Vec<PluginManifest>>,
    service_map: RwLock<HashMap<(String, String), String>>,
    persistence: Option<Arc<dyn PluginConfigPersistence>>,
    client: reqwest::Client,
    catalog_source: catalog::CatalogSource,
}

impl PluginsFeature {
    fn register_configured_services(&self, plugins: Vec<PluginConfig>) {
        let Ok(mut guard) = self.service_map.write() else {
            return;
        };
        for plugin in plugins {
            for (service_id, service) in plugin.services {
                tracing::info!(
                    plugin = %plugin.id,
                    service = %service_id,
                    target = %service.target,
                    "registered plugin service from config"
                );
                guard.insert((plugin.id.clone(), service_id), service.target);
            }
        }
    }

    #[must_use]
    pub fn new(plugins_path: Option<PathBuf>) -> Self {
        let manifests = match &plugins_path {
            Some(dir) => discover_plugins(dir),
            None => Vec::new(),
        };

        Self {
            plugins_path,
            manifests: RwLock::new(manifests),
            service_map: RwLock::new(HashMap::new()),
            persistence: None,
            client: reqwest::Client::new(),
            catalog_source: catalog::CatalogSource::from_config(),
        }
    }

    #[must_use]
    pub fn with_persistence(mut self, persistence: Arc<dyn PluginConfigPersistence>) -> Self {
        if let Ok(snapshot) = persistence.load() {
            if let Ok(mut guard) = self.service_map.write() {
                for (plugin_id, services) in snapshot {
                    for (svc_id, target) in services {
                        guard.insert((plugin_id.clone(), svc_id), target.target);
                    }
                }
            }
        }
        self.persistence = Some(persistence);
        self
    }
}

fn discover_plugins(plugins_dir: &PathBuf) -> Vec<PluginManifest> {
    if !plugins_dir.is_dir() {
        tracing::info!(path = %plugins_dir.display(), "plugins directory does not exist yet");
        return Vec::new();
    }

    let entries = match std::fs::read_dir(plugins_dir) {
        Ok(e) => e,
        Err(e) => {
            tracing::warn!(path = %plugins_dir.display(), error = %e, "failed to read plugins directory");
            return Vec::new();
        }
    };

    let mut discovered = Vec::new();
    for entry in entries.flatten() {
        let entry_path = entry.path();
        if !entry_path.is_dir() {
            continue;
        }

        let manifest = read_manifest_file(&entry_path)
            .and_then(|(manifest_path, content)| parse_manifest(&manifest_path, &content));
        discovered.extend(manifest);
    }

    discovered
}

/// Support either entry_path/plugin.json or entry_path/<subdir>/plugin.json
fn read_manifest_file(entry_path: &Path) -> Option<(PathBuf, String)> {
    if let Ok(content) = std::fs::read_to_string(entry_path.join("plugin.json")) {
        return Some((entry_path.join("plugin.json"), content));
    }
    let sub_entries = std::fs::read_dir(entry_path).ok()?;
    for sub_entry in sub_entries.flatten() {
        let sub_path = sub_entry.path();
        if sub_path.is_dir() {
            let sub_manifest = sub_path.join("plugin.json");
            if let Ok(c) = std::fs::read_to_string(&sub_manifest) {
                return Some((sub_manifest, c));
            }
        }
    }
    None
}

fn parse_manifest(manifest_path: &Path, content: &str) -> Option<PluginManifest> {
    let manifest: PluginManifest = match serde_json::from_str(content) {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!(
                path = %manifest_path.display(),
                error = %e,
                "failed to parse plugin manifest"
            );
            return None;
        }
    };

    if manifest.id.is_empty() || manifest.entrypoint.is_empty() {
        tracing::warn!(
            path = %manifest_path.display(),
            "plugin manifest missing required fields (id, entrypoint)"
        );
        return None;
    }

    tracing::info!(
        plugin = %manifest.id,
        name = %manifest.name,
        version = %manifest.version,
        "discovered plugin"
    );
    Some(manifest)
}

impl PluginsFeature {
    async fn install(&self, body: Option<&str>) -> Response<Vec<u8>> {
        handlers::handle_install_plugin(
            &self.client,
            self.plugins_path.as_deref(),
            &self.manifests,
            body,
        )
        .await
    }

    async fn proxy_to_service(
        &self,
        ctx: &HttpContext<'_>,
        plugin_id: &str,
        service_id: &str,
        proxy_path: &str,
    ) -> Response<Vec<u8>> {
        let target = self.service_map.read().ok().and_then(|g| {
            g.get(&(plugin_id.to_owned(), service_id.to_owned()))
                .cloned()
        });
        match target {
            Some(target_url) => {
                handlers::handle_proxy_service(
                    &self.client,
                    &target_url,
                    proxy_path,
                    ctx.query,
                    ctx.method,
                    ctx.body,
                    ctx.headers,
                )
                .await
            }
            None => json_err(
                StatusCode::NOT_FOUND,
                &format!("service {service_id} not found for plugin {plugin_id}"),
            ),
        }
    }

    /// Reload persisted service configuration into the in-memory map.
    ///
    /// A failed persistence load is an error: callers must not serve or
    /// mutate plugin configuration based on an incomplete effective map.
    fn refresh_effective_config(&self) -> Result<(), PersistenceError> {
        let Some(persistence) = &self.persistence else {
            return Ok(());
        };
        // Lock before loading so a concurrent save cannot be overwritten with an older snapshot.
        let Ok(mut guard) = self.service_map.write() else {
            return Ok(());
        };
        for (plugin_id, services) in persistence.load()? {
            for (svc_id, target) in services {
                guard.insert((plugin_id.clone(), svc_id), target.target);
            }
        }
        Ok(())
    }

    /// Ensure persisted service configuration is loaded before serving or
    /// mutating plugin configuration.
    fn ensure_effective_config(&self, route: &PluginRoute) -> Option<Response<Vec<u8>>> {
        if matches!(
            route,
            PluginRoute::GetPluginConfig(_) | PluginRoute::ConfigurePlugin(_)
        ) {
            if let Err(error) = self.refresh_effective_config() {
                tracing::warn!(error = %error, "failed to reload plugin configuration");
                return Some(json_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &format!("failed to load plugin configuration: {error}"),
                ));
            }
        }
        None
    }

    fn serve_file_route(&self, plugin_id: &str, file_path: &str) -> Response<Vec<u8>> {
        match &self.plugins_path {
            Some(p) => handlers::handle_serve_file(p, plugin_id, file_path),
            None => json_err(StatusCode::NOT_FOUND, "plugins directory not configured"),
        }
    }
}

#[async_trait::async_trait]
impl Feature for PluginsFeature {
    fn name(&self) -> &'static str {
        "plugins"
    }

    fn register_filters(&self, _registry: &mut FilterRegistry) {}

    fn pipeline_extensions(&self) -> Vec<Box<dyn PipelineExtension>> {
        vec![]
    }

    // A proxied call lasts as long as its upstream service takes to answer.
    fn bypasses_write_limit(&self, method: &str, path: &str) -> bool {
        matches!(
            resolve_plugin_route(method, path),
            PluginRoute::ProxyService(..)
        )
    }

    async fn handle_route(&self, ctx: &HttpContext<'_>) -> Option<Response<Vec<u8>>> {
        let route = resolve_plugin_route(ctx.method, ctx.path);
        if let Some(response) = self.ensure_effective_config(&route) {
            return Some(response);
        }
        Some(match route {
            PluginRoute::Catalog => {
                catalog::handle_catalog(&self.client, &self.catalog_source).await
            }
            PluginRoute::ListPlugins => handlers::handle_list_plugins(&self.manifests),
            PluginRoute::InstallPlugin => self.install(ctx.body).await,
            PluginRoute::GetPluginConfig(plugin_id) => {
                handlers::handle_get_plugin_config(&plugin_id, &self.service_map)
            }
            PluginRoute::ConfigurePlugin(plugin_id) => handlers::handle_configure_plugin(
                &plugin_id,
                &self.service_map,
                self.persistence.as_ref(),
                ctx.body,
            ),
            PluginRoute::ServeFile(plugin_id, file_path) => {
                self.serve_file_route(&plugin_id, &file_path)
            }
            PluginRoute::ProxyService(plugin_id, service_id, proxy_path) => {
                self.proxy_to_service(ctx, &plugin_id, &service_id, &proxy_path)
                    .await
            }
            PluginRoute::NotFound => return None,
        })
    }

    fn load_yaml_config(&self, root: &serde_yaml::Value) {
        if let Some(plugins_val) = root.get("plugins") {
            match serde_yaml::from_value::<Vec<PluginConfig>>(plugins_val.clone()) {
                Ok(plugins) => self.register_configured_services(plugins),
                Err(error) => tracing::warn!(error = %error, "invalid plugins configuration"),
            }
        }

        // Apply persisted service configuration overrides on top of YAML defaults
        if let Some(persist) = &self.persistence {
            if let Ok(snapshot) = persist.load() {
                if let Ok(mut guard) = self.service_map.write() {
                    for (plugin_id, services) in snapshot {
                        for (svc_id, target) in services {
                            guard.insert((plugin_id.clone(), svc_id), target.target);
                        }
                    }
                }
            }
        }
    }

    fn load_env_config(&self) {}
}

#[cfg(test)]
mod tests {
    use super::PluginsFeature;
    use wanaku_types::feature::{Feature, HttpContext};

    #[test]
    fn only_proxy_routes_bypass_the_write_limit() {
        let feature = PluginsFeature::new(None);
        assert!(feature.bypasses_write_limit("POST", "/api/plugins/demo/service/items"));
        assert!(!feature.bypasses_write_limit("POST", "/api/v1/plugins/install"));
        assert!(!feature.bypasses_write_limit("PUT", "/api/v1/plugins/demo/config"));
        assert!(!feature.bypasses_write_limit("POST", "/api/v1/forwards"));
    }

    fn persisted_feature() -> Result<(PluginsFeature, tempfile::TempDir), Box<dyn std::error::Error>>
    {
        use std::collections::HashMap;
        use std::sync::Arc;

        use crate::api::PluginServiceTarget;
        use crate::persistence::{FilePluginConfigPersistence, PluginConfigPersistence};

        let dir = tempfile::tempdir()?;
        let persistence = Arc::new(FilePluginConfigPersistence::new(
            dir.path().join("plugins-config.json"),
        ));
        let snapshot = HashMap::from([(
            "demo".to_owned(),
            HashMap::from([(
                "chat".to_owned(),
                PluginServiceTarget {
                    target: "http://persisted:8080".to_owned(),
                },
            )]),
        )]);
        persistence.save(&snapshot)?;
        let feature = PluginsFeature::new(None).with_persistence(persistence);
        Ok((feature, dir))
    }

    fn persisted_yaml_root() -> Result<serde_yaml::Value, serde_yaml::Error> {
        serde_yaml::from_str(
            r#"
plugins:
  - id: demo
    services:
      chat:
        target: "http://yaml:8080"
      extra:
        target: "http://extra:8080"
"#,
        )
    }

    #[test]
    fn effective_plugin_services_merge_yaml_and_persisted_overrides()
    -> Result<(), Box<dyn std::error::Error>> {
        let (feature, _dir) = persisted_feature()?;
        let root = persisted_yaml_root()?;
        feature.load_yaml_config(&root);

        let response = crate::handlers::handle_get_plugin_config("demo", &feature.service_map);
        let body: serde_json::Value = serde_json::from_slice(&response.into_body())?;
        assert_eq!(
            body["data"]["services"]["chat"]["target"],
            "http://persisted:8080"
        );
        assert_eq!(
            body["data"]["services"]["extra"]["target"],
            "http://extra:8080"
        );
        Ok(())
    }

    #[tokio::test]
    async fn config_get_returns_500_when_persisted_config_is_unreadable()
    -> Result<(), Box<dyn std::error::Error>> {
        let (feature, dir) = persisted_feature()?;
        std::fs::write(dir.path().join("plugins-config.json"), "{")?;
        let headers = http::HeaderMap::new();
        let response = feature
            .handle_route(&HttpContext::new(
                "GET",
                "/api/v1/plugins/demo/config",
                None,
                None,
                &headers,
            ))
            .await;
        assert_eq!(
            response.map(|response| response.status()),
            Some(http::StatusCode::INTERNAL_SERVER_ERROR)
        );
        Ok(())
    }

    #[test]
    fn load_yaml_config_registers_plugin_services() {
        let feature = PluginsFeature::new(None);
        let root: serde_yaml::Value = serde_yaml::from_str(
            r#"
plugins:
  - id: customer-management
    services:
      customer-api:
        target: "http://customer-service:8080"
"#,
        )
        .unwrap();

        feature.load_yaml_config(&root);

        let services = feature.service_map.read().unwrap();
        assert_eq!(
            services
                .get(&("customer-management".to_owned(), "customer-api".to_owned()))
                .map(String::as_str),
            Some("http://customer-service:8080")
        );
    }
}
