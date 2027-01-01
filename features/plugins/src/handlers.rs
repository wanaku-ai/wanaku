use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use http::{Response, StatusCode};
use tracing::warn;
use wanaku_types::http_response::{json_err, json_ok};

use crate::api::{
    ConfigurePluginRequest, InstallPluginRequest, InstallPluginResponse, PluginConfigResponse,
    PluginServiceTarget,
};
use crate::installer::{InstallError, install_plugin_from_url};
use crate::manifest::PluginManifest;
use crate::persistence::{PluginConfigPersistence, PluginsConfigSnapshot};

pub(crate) fn handle_list_plugins(manifests: &RwLock<Vec<PluginManifest>>) -> Response<Vec<u8>> {
    let list = manifests.read().map(|m| m.clone()).unwrap_or_default();
    let data = serde_json::to_value(list).unwrap_or(serde_json::Value::Array(vec![]));
    json_ok(&data)
}

pub(crate) async fn handle_install_plugin(
    client: &reqwest::Client,
    plugins_path: Option<&Path>,
    manifests: &RwLock<Vec<PluginManifest>>,
    body: Option<&str>,
) -> Response<Vec<u8>> {
    let Some(plugins_dir) = plugins_path else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "plugins directory not configured on server (use --plugins-path)",
        );
    };

    let req: InstallPluginRequest = match parse_body(body) {
        Ok(request) => request,
        Err(message) => return json_err(StatusCode::BAD_REQUEST, &message),
    };

    match install_plugin_from_url(client, plugins_dir, &req.id, &req.version, &req.url).await {
        Ok(manifest) => {
            if let Ok(mut guard) = manifests.write() {
                guard.retain(|m| m.id != manifest.id);
                guard.push(manifest.clone());
            }
            let val = serde_json::to_value(&InstallPluginResponse { manifest })
                .unwrap_or(serde_json::Value::Null);
            json_ok(&val)
        }
        Err(e) => {
            warn!(plugin = %req.id, error = %e, "plugin installation failed");
            json_err(install_error_status(&e), &e.to_string())
        }
    }
}

const fn install_error_status(error: &InstallError) -> StatusCode {
    match error {
        InstallError::PluginsPathNotConfigured
        | InstallError::InsecurePath(_)
        | InstallError::InvalidManifest
        | InstallError::IdMismatch(_, _) => StatusCode::BAD_REQUEST,
        InstallError::DownloadFailed(_) => StatusCode::BAD_GATEWAY,
        InstallError::InvalidArchive(_) | InstallError::ManifestError(_) | InstallError::Io(_) => {
            StatusCode::UNPROCESSABLE_ENTITY
        }
    }
}

fn save_config(
    persistence: &dyn PluginConfigPersistence,
    plugin_id: &str,
    request: &ConfigurePluginRequest,
) -> Result<(), wanaku_types::persistence::PersistenceError> {
    let mut snapshot: PluginsConfigSnapshot = persistence.load()?;
    snapshot.insert(plugin_id.to_owned(), request.services.clone());
    persistence.save(&snapshot)
}

fn parse_body<T: serde::de::DeserializeOwned>(body: Option<&str>) -> Result<T, String> {
    let raw = body.ok_or("request body required")?;
    serde_json::from_str(raw).map_err(|error| format!("invalid request JSON: {error}"))
}

pub(crate) fn handle_get_plugin_config(
    plugin_id: &str,
    service_map: &RwLock<HashMap<(String, String), String>>,
) -> Response<Vec<u8>> {
    let Ok(guard) = service_map.read() else {
        return json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "plugin configuration unavailable",
        );
    };
    let services = guard
        .iter()
        .filter(|((id, _), _)| id == plugin_id)
        .map(|((_, service), target)| {
            (
                service.clone(),
                PluginServiceTarget {
                    target: target.clone(),
                },
            )
        })
        .collect();
    let config = PluginConfigResponse { services };
    let value = serde_json::to_value(config).unwrap_or(serde_json::Value::Null);
    json_ok(&value)
}

pub(crate) fn handle_configure_plugin(
    plugin_id: &str,
    service_map: &RwLock<HashMap<(String, String), String>>,
    persistence: Option<&Arc<dyn PluginConfigPersistence>>,
    body: Option<&str>,
) -> Response<Vec<u8>> {
    let req: ConfigurePluginRequest = match parse_body(body) {
        Ok(request) => request,
        Err(message) => return json_err(StatusCode::BAD_REQUEST, &message),
    };

    let Ok(mut guard) = service_map.write() else {
        return json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "plugin configuration unavailable",
        );
    };
    if let Some(persist) = persistence
        && let Err(error) = save_config(persist.as_ref(), plugin_id, &req)
    {
        warn!(plugin = %plugin_id, %error, "failed to persist plugin configuration");
        return json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "failed to persist configuration",
        );
    }

    guard.retain(|(id, _), _| id != plugin_id);
    for (service, target) in req.services {
        guard.insert((plugin_id.to_owned(), service), target.target);
    }

    json_ok(&serde_json::json!({"status": "ok"}))
}

#[expect(clippy::expect_used, reason = "valid static file response")]
pub(crate) fn handle_serve_file(
    plugins_path: &Path,
    plugin_id: &str,
    file_path: &str,
) -> Response<Vec<u8>> {
    let plugin_root = plugins_path.join(plugin_id);
    let effective_root = effective_plugin_root(&plugin_root);

    let target = if file_path.is_empty() {
        effective_root.join("index.html")
    } else {
        effective_root.join(file_path)
    };

    let Ok(canonical) = target.canonicalize() else {
        return json_err(StatusCode::NOT_FOUND, "file not found");
    };

    let Ok(canonical_root) = plugin_root.canonicalize() else {
        return json_err(StatusCode::NOT_FOUND, "plugin not found");
    };

    if !canonical.starts_with(&canonical_root) {
        return json_err(StatusCode::FORBIDDEN, "forbidden");
    }

    let Ok(body) = std::fs::read(&canonical) else {
        return json_err(StatusCode::NOT_FOUND, "file not found");
    };

    let content_type = mime_for_path(canonical.to_str().unwrap_or(""));

    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", content_type)
        .header("Content-Length", body.len())
        .body(body)
        .expect("valid static response")
}

/// Locate effective root (either plugin_root itself or nested directory if plugin.json is nested)
fn effective_plugin_root(plugin_root: &Path) -> PathBuf {
    if plugin_root.join("plugin.json").exists() {
        plugin_root.to_path_buf()
    } else if let Ok(sub_entries) = std::fs::read_dir(plugin_root) {
        let mut found = plugin_root.to_path_buf();
        for sub_entry in sub_entries.flatten() {
            let sub_path = sub_entry.path();
            if sub_path.is_dir() && sub_path.join("plugin.json").exists() {
                found = sub_path;
                break;
            }
        }
        found
    } else {
        plugin_root.to_path_buf()
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "proxy handler requires full HTTP context"
)]
pub(crate) async fn handle_proxy_service(
    client: &reqwest::Client,
    target_url: &str,
    path: &str,
    query: Option<&str>,
    method: &str,
    body: Option<&str>,
    headers: &http::HeaderMap,
) -> Response<Vec<u8>> {
    let url = match query {
        Some(q) => format!("{target_url}{path}?{q}"),
        None => format!("{target_url}{path}"),
    };

    let Ok(req_method) = method.parse::<reqwest::Method>() else {
        return json_err(
            StatusCode::BAD_REQUEST,
            &format!("unsupported method: {method}"),
        );
    };

    let mut request = client.request(req_method, &url);

    request = request.header(http::header::ACCEPT, accept_header(headers));

    if let Some(b) = body {
        request = request
            .header("Content-Type", "application/json")
            .body(b.to_owned());
    }

    match request.send().await {
        Ok(response) => read_proxy_response(response).await,
        Err(e) => {
            warn!(url = %url, error = %e, "plugin proxy request failed");
            json_err(StatusCode::BAD_GATEWAY, "upstream request failed")
        }
    }
}

fn accept_header(headers: &http::HeaderMap) -> &str {
    headers
        .get(http::header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json")
}

async fn read_proxy_response(response: reqwest::Response) -> Response<Vec<u8>> {
    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream")
        .to_owned();
    let response_body = match response.bytes().await {
        Ok(b) => b.to_vec(),
        Err(e) => {
            warn!(error = %e, "failed to read plugin proxy response body");
            return json_err(StatusCode::BAD_GATEWAY, "upstream response read failed");
        }
    };

    build_proxy_response(status, &content_type, response_body)
}

#[expect(clippy::expect_used, reason = "valid static response")]
fn build_proxy_response(status: u16, content_type: &str, body: Vec<u8>) -> Response<Vec<u8>> {
    Response::builder()
        .status(status)
        .header("Content-Type", content_type)
        .header("Content-Length", body.len())
        .body(body)
        .expect("valid proxy response")
}

fn mime_for_path(path: &str) -> &'static str {
    match path.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "application/javascript",
        Some("css") => "text/css",
        Some("json") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("ttf") => "font/ttf",
        Some("wasm") => "application/wasm",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::{handle_get_plugin_config, mime_for_path};

    #[test]
    fn get_plugin_config_returns_only_requested_plugin_services()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{HashMap, RwLock, StatusCode};
        let services = RwLock::new(HashMap::from([
            (
                ("demo".to_owned(), "chat".to_owned()),
                "http://chat.example:8080".to_owned(),
            ),
            (
                ("other".to_owned(), "chat".to_owned()),
                "http://other.example:8080".to_owned(),
            ),
        ]));
        let response = handle_get_plugin_config("demo", &services);
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(&response.into_body())?;
        assert_eq!(
            body["data"]["services"]["chat"]["target"],
            "http://chat.example:8080"
        );
        assert_eq!(
            body["data"]["services"]
                .as_object()
                .map(serde_json::Map::len),
            Some(1)
        );
        Ok(())
    }

    #[test]
    fn get_plugin_config_returns_empty_services_for_unconfigured_plugin()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{HashMap, RwLock, StatusCode};
        let services = RwLock::new(HashMap::new());
        let response = handle_get_plugin_config("demo", &services);
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(&response.into_body())?;
        assert_eq!(body["data"]["services"], serde_json::json!({}));
        Ok(())
    }

    #[test]
    fn failed_write_keeps_previous_service_target() -> Result<(), Box<dyn std::error::Error>> {
        use super::{
            Arc, HashMap, PluginConfigPersistence, RwLock, StatusCode, handle_configure_plugin,
        };
        use crate::persistence::FilePluginConfigPersistence;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("plugins.json");
        std::fs::create_dir(path.with_extension("json.tmp"))?;
        let persistence: Arc<dyn PluginConfigPersistence> =
            Arc::new(FilePluginConfigPersistence::new(path));
        let key = ("example".to_owned(), "chat".to_owned());
        let services = RwLock::new(HashMap::from([(key.clone(), "original".to_owned())]));
        let response = handle_configure_plugin(
            "example",
            &services,
            Some(&persistence),
            Some(r#"{"services":{"chat":{"target":"replacement"}}}"#),
        );
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let map = services.into_inner().map_err(|_| "poisoned service map")?;
        assert_eq!(map.get(&key).map(String::as_str), Some("original"));
        Ok(())
    }

    #[test]
    fn mime_for_path_serves_wasm_for_streaming_instantiation() {
        assert_eq!(
            mime_for_path("/plugins/demo/module.wasm"),
            "application/wasm"
        );
    }

    #[test]
    fn mime_for_path_maps_common_assets() {
        assert_eq!(mime_for_path("logo.jpg"), "image/jpeg");
        assert_eq!(mime_for_path("logo.jpeg"), "image/jpeg");
        assert_eq!(mime_for_path("logo.gif"), "image/gif");
        assert_eq!(mime_for_path("logo.webp"), "image/webp");
        assert_eq!(mime_for_path("font.ttf"), "font/ttf");
        assert_eq!(mime_for_path("data.bin"), "application/octet-stream");
    }
}
