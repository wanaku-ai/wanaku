#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PluginRoute {
    ListPlugins,
    Catalog,
    InstallPlugin,
    GetPluginConfig(String),
    ConfigurePlugin(String),
    ServeFile(String, String),
    ProxyService(String, String, String),
    NotFound,
}

pub(crate) fn is_valid_segment(s: &str) -> bool {
    !s.is_empty() && s != "." && s != ".." && !s.contains('/') && !s.contains('\\')
}

pub(crate) fn resolve_plugin_route(method: &str, path: &str) -> PluginRoute {
    if let Some(suffix) = path.strip_prefix("/api/v1/plugins") {
        return management_route(method, suffix);
    }

    if method == "GET"
        && let Some(rest) = path.strip_prefix("/plugins/")
    {
        return serve_file_route(rest);
    }

    if let Some(rest) = path.strip_prefix("/api/plugins/") {
        return proxy_route(rest);
    }

    PluginRoute::NotFound
}

fn management_route(method: &str, suffix: &str) -> PluginRoute {
    match (method, suffix) {
        ("GET", "/catalog" | "/catalog/") => PluginRoute::Catalog,
        ("GET", "" | "/") => PluginRoute::ListPlugins,
        ("GET", rest) => config_plugin_id(rest)
            .map(|plugin_id| PluginRoute::GetPluginConfig(plugin_id.to_owned()))
            .unwrap_or(PluginRoute::NotFound),
        ("POST", "/install" | "/install/") => PluginRoute::InstallPlugin,
        ("PUT", rest) => config_plugin_id(rest)
            .map(|plugin_id| PluginRoute::ConfigurePlugin(plugin_id.to_owned()))
            .unwrap_or(PluginRoute::NotFound),
        _ => PluginRoute::NotFound,
    }
}

fn config_plugin_id(suffix: &str) -> Option<&str> {
    let rest = suffix.strip_prefix('/')?;
    let plugin_id = rest
        .strip_suffix("/config")
        .or_else(|| rest.strip_suffix("/config/"))?;
    is_valid_segment(plugin_id).then_some(plugin_id)
}

fn serve_file_route(rest: &str) -> PluginRoute {
    let (id, file_path) = match rest.split_once('/') {
        Some((id, p)) => (id, p),
        None => (rest, ""),
    };
    if !is_valid_segment(id) {
        return PluginRoute::NotFound;
    }
    PluginRoute::ServeFile(id.to_owned(), file_path.to_owned())
}

fn proxy_route(rest: &str) -> PluginRoute {
    let Some((id, remainder)) = rest.split_once('/') else {
        return PluginRoute::NotFound;
    };
    if !is_valid_segment(id) {
        return PluginRoute::NotFound;
    }
    let (service, proxy_path) = match remainder.split_once('/') {
        Some((svc, p)) => (svc, format!("/{p}")),
        None => (remainder, String::new()),
    };
    if !is_valid_segment(service) {
        return PluginRoute::NotFound;
    }
    PluginRoute::ProxyService(id.to_owned(), service.to_owned(), proxy_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_plugins() {
        assert_eq!(
            resolve_plugin_route("GET", "/api/v1/plugins"),
            PluginRoute::ListPlugins
        );
    }

    #[test]
    fn list_plugins_trailing_slash() {
        assert_eq!(
            resolve_plugin_route("GET", "/api/v1/plugins/"),
            PluginRoute::ListPlugins
        );
    }

    #[test]
    fn list_plugins_wrong_method() {
        assert_eq!(
            resolve_plugin_route("DELETE", "/api/v1/plugins"),
            PluginRoute::NotFound
        );
    }

    #[test]
    fn catalog_route() {
        for path in ["/api/v1/plugins/catalog", "/api/v1/plugins/catalog/"] {
            assert_eq!(resolve_plugin_route("GET", path), PluginRoute::Catalog);
            assert_eq!(resolve_plugin_route("POST", path), PluginRoute::NotFound);
        }
    }

    #[test]
    fn install_plugin_route() {
        assert_eq!(
            resolve_plugin_route("POST", "/api/v1/plugins/install"),
            PluginRoute::InstallPlugin
        );
    }

    #[test]
    fn configure_plugin_route() {
        assert_eq!(
            resolve_plugin_route("PUT", "/api/v1/plugins/my-plugin/config"),
            PluginRoute::ConfigurePlugin("my-plugin".to_owned())
        );
    }

    #[test]
    fn get_plugin_config_route() {
        assert_eq!(
            resolve_plugin_route("GET", "/api/v1/plugins/my-plugin/config"),
            PluginRoute::GetPluginConfig("my-plugin".to_owned())
        );
    }

    #[test]
    fn get_plugin_config_route_rejects_invalid_id() {
        assert_eq!(
            resolve_plugin_route("GET", "/api/v1/plugins/../config"),
            PluginRoute::NotFound
        );
        assert_eq!(
            resolve_plugin_route("GET", "/api/v1/plugins/config"),
            PluginRoute::NotFound
        );
    }

    #[test]
    fn serve_file_with_path() {
        assert_eq!(
            resolve_plugin_route("GET", "/plugins/my-plugin/assets/style.css"),
            PluginRoute::ServeFile("my-plugin".to_owned(), "assets/style.css".to_owned())
        );
    }

    #[test]
    fn serve_file_root() {
        assert_eq!(
            resolve_plugin_route("GET", "/plugins/my-plugin"),
            PluginRoute::ServeFile("my-plugin".to_owned(), String::new())
        );
    }

    #[test]
    fn serve_file_empty_id() {
        assert_eq!(
            resolve_plugin_route("GET", "/plugins/"),
            PluginRoute::NotFound
        );
    }

    #[test]
    fn proxy_service_with_path() {
        assert_eq!(
            resolve_plugin_route("POST", "/api/plugins/my-plugin/chat/messages/list"),
            PluginRoute::ProxyService(
                "my-plugin".to_owned(),
                "chat".to_owned(),
                "/messages/list".to_owned()
            )
        );
    }

    #[test]
    fn proxy_service_root() {
        assert_eq!(
            resolve_plugin_route("GET", "/api/plugins/my-plugin/chat"),
            PluginRoute::ProxyService("my-plugin".to_owned(), "chat".to_owned(), String::new())
        );
    }

    #[test]
    fn proxy_service_missing_service() {
        assert_eq!(
            resolve_plugin_route("GET", "/api/plugins/my-plugin"),
            PluginRoute::NotFound
        );
    }

    #[test]
    fn unrelated_path() {
        assert_eq!(
            resolve_plugin_route("GET", "/api/v1/tools"),
            PluginRoute::NotFound
        );
    }

    #[test]
    fn serve_file_rejects_dotdot_traversal() {
        assert_eq!(
            resolve_plugin_route("GET", "/plugins/../etc/passwd"),
            PluginRoute::NotFound
        );
    }

    #[test]
    fn serve_file_rejects_single_dot() {
        assert_eq!(
            resolve_plugin_route("GET", "/plugins/./file.js"),
            PluginRoute::NotFound
        );
    }

    #[test]
    fn proxy_rejects_dotdot_plugin_id() {
        assert_eq!(
            resolve_plugin_route("POST", "/api/plugins/../svc/path"),
            PluginRoute::NotFound
        );
    }

    #[test]
    fn proxy_rejects_dotdot_service_id() {
        assert_eq!(
            resolve_plugin_route("POST", "/api/plugins/ok/../path"),
            PluginRoute::NotFound
        );
    }
}
