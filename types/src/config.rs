//! Centralized environment variable configuration for Wanaku.
//!
//! All `WANAKU_*` environment variables are read once at startup via
//! [`LazyLock`] and exposed through the [`ENV`] static. No other module
//! should call `std::env::var` for these variables directly.
//!
//! Feature-specific env vars are owned by their respective feature crates,
//! not this module.

use std::path::PathBuf;
use std::sync::LazyLock;

use crate::startup::AuthBoundary;

/// Management API listen address (default `127.0.0.1:8080`).
const WANAKU_MGMT_LISTEN: &str = "WANAKU_MGMT_LISTEN";

/// MCP listen address in the embedded pipeline (default `127.0.0.1:8081`).
const WANAKU_MCP_LISTEN: &str = "WANAKU_MCP_LISTEN";

/// Inference listen address in the embedded pipeline (default `127.0.0.1:8083`).
const WANAKU_INFERENCE_LISTEN: &str = "WANAKU_INFERENCE_LISTEN";

/// Inference backend address (default `127.0.0.1:11434`).
const WANAKU_INFERENCE_UPSTREAM: &str = "WANAKU_INFERENCE_UPSTREAM";

/// Persistence backend selector. Defaults to `"file"` (JSON file persistence).
/// Set to `"redb"` to keep the registry in an embedded redb database, or to
/// `"none"` to disable persistence entirely.
const WANAKU_PERSIST_BACKEND: &str = "WANAKU_PERSIST_BACKEND";

/// Directory where `registry.json` is stored (default `$HOME/.wanaku/server`).
/// Used by both the JSON and redb backends.
const WANAKU_PERSIST_PATH: &str = "WANAKU_PERSIST_PATH";

/// Filesystem path to serve the admin UI from instead of the embedded assets.
/// Unset uses the compiled-in [`rust_embed`] bundle.
const WANAKU_UI_PATH: &str = "WANAKU_UI_PATH";

/// Value for the `Access-Control-Allow-Origin` header on all HTTP responses
/// (management API, MCP endpoint, and CORS preflight).
/// Defaults to `"*"`. Set to a specific origin (e.g. `http://localhost:3000`) in production.
const WANAKU_CORS_ORIGIN: &str = "WANAKU_CORS_ORIGIN";

/// Comma-separated list of HTTP header names to forward from incoming MCP
/// requests to downstream tool invocations (e.g. `Authorization,DPoP`).
/// Empty by default — no headers are forwarded unless explicitly configured.
/// Per-tool overrides are configured via the `wanaku.forward_headers` label
/// on individual `ToolEntry` records.
const WANAKU_FORWARD_HEADERS: &str = "WANAKU_FORWARD_HEADERS";

/// Interval, in seconds, between background re-checks of forwards that are
/// currently marked unavailable. A previously unreachable forward is probed
/// again on each tick and flipped back to available once it recovers, without
/// requiring a manual refresh. Defaults to `30`. Set to `0` to disable the
/// background reconnect loop entirely.
const WANAKU_FORWARD_HEALTHCHECK_INTERVAL: &str = "WANAKU_FORWARD_HEALTHCHECK_INTERVAL";

/// Public HTTP or HTTPS base URL of the MCP endpoint, as clients reach it
/// (e.g. `https://mcp.example.com`). The management API returns it so the
/// admin UI can show namespace MCP addresses. Unset keeps the UI default,
/// which derives the address from the browser location and port 8081.
const WANAKU_MCP_PUBLIC_URL: &str = "WANAKU_MCP_PUBLIC_URL";

/// Default interval (seconds) between background forward reconnect probes.
const DEFAULT_FORWARD_HEALTHCHECK_INTERVAL_SECS: u64 = 30;

/// Durable storage engine selected by [`WANAKU_PERSIST_BACKEND`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PersistBackend {
    /// JSON files, one per state kind.
    #[default]
    File,
    /// Embedded redb database file (`wanaku.redb`) for registry, governance, plugins, and audit.
    Redb,
}

/// Persistence settings, present only when enabled.
#[derive(Debug, Clone)]
pub struct PersistEnv {
    /// Directory containing the persistence files.
    pub dir: PathBuf,
    /// Storage engine for the registry.
    pub backend: PersistBackend,
}

const WANAKU_AUTH_BOUNDARY: &str = "WANAKU_AUTH_BOUNDARY";

/// Typed snapshot of all `WANAKU_*` environment variables.
#[derive(Debug, Clone)]
pub struct WanakuEnv {
    /// Management API listen address.
    pub mgmt_listen: String,
    /// Operator declaration for the deployment authentication boundary.
    pub auth_boundary: AuthBoundary,
    /// MCP listener address in the embedded pipeline.
    pub mcp_listen: String,
    /// Inference listener address in the embedded pipeline.
    pub inference_listen: String,
    /// A2A listener address.
    pub a2a_listen: String,
    /// Public origin used for managed A2A URLs.
    pub a2a_public_url: String,
    /// Public base URL of the MCP endpoint, without a trailing slash.
    /// `None` when unset or invalid.
    pub mcp_public_url: Option<String>,
    /// Inference upstream `host:port` for the proxy load-balancer endpoint.
    pub inference_upstream: String,
    /// Path prefix extracted from the upstream URL (e.g. `/api` from
    /// `https://host/api`). Empty when the upstream is a bare `host:port`.
    pub inference_path_prefix: String,
    /// SNI hostname for TLS upstream connections. `None` means plain TCP.
    pub inference_tls_sni: Option<String>,
    /// File-persistence config. `None` when persistence is disabled.
    pub persist: Option<PersistEnv>,
    /// Override path for serving the admin UI from the filesystem.
    pub ui_path: Option<PathBuf>,
    /// Value for the `Access-Control-Allow-Origin` header on all HTTP responses.
    pub cors_origin: String,
    /// Global allowlist of HTTP header names forwarded to downstream tool calls.
    pub forward_headers: Vec<String>,
    /// Interval between background re-checks of unavailable forwards.
    /// `None` disables the background reconnect loop.
    pub forward_healthcheck_interval: Option<std::time::Duration>,
}

/// Global configuration, initialized lazily on first access.
pub static ENV: LazyLock<WanakuEnv> = LazyLock::new(|| {
    WanakuEnv::from_lookup(|key| {
        let value = std::env::var(key).ok()?;
        if key == WANAKU_PERSIST_BACKEND && !matches!(value.as_str(), "none" | "redb" | "file") {
            tracing::warn!(
                value,
                "unknown WANAKU_PERSIST_BACKEND value; using file persistence"
            );
        }
        Some(value)
    })
});

impl WanakuEnv {
    /// Parse a startup snapshot from an explicit lookup. Missing values use existing defaults.
    #[must_use]
    pub fn from_lookup(mut lookup: impl FnMut(&str) -> Option<String>) -> Self {
        let persist = parse_persist_env(&mut lookup);

        let parsed = parse_upstream(
            &lookup(WANAKU_INFERENCE_UPSTREAM).unwrap_or_else(|| "127.0.0.1:11434".to_owned()),
        );

        Self {
            auth_boundary: match lookup(WANAKU_AUTH_BOUNDARY).as_deref() {
                Some("trusted_proxy") => AuthBoundary::TrustedProxy,
                Some("public_unauthenticated_dev") => AuthBoundary::PublicUnauthenticatedDev,
                _ => AuthBoundary::Unspecified,
            },
            mcp_listen: lookup(WANAKU_MCP_LISTEN).unwrap_or_else(|| "127.0.0.1:8081".to_owned()),
            inference_listen: lookup(WANAKU_INFERENCE_LISTEN)
                .unwrap_or_else(|| "127.0.0.1:8083".to_owned()),
            a2a_listen: lookup("WANAKU_A2A_LISTEN").unwrap_or_else(|| "127.0.0.1:8084".to_owned()),
            a2a_public_url: lookup("WANAKU_A2A_PUBLIC_URL")
                .unwrap_or_else(|| "http://127.0.0.1:8084/".to_owned()),
            mcp_public_url: parse_mcp_public_url(lookup(WANAKU_MCP_PUBLIC_URL).as_deref()),
            mgmt_listen: lookup(WANAKU_MGMT_LISTEN).unwrap_or_else(|| "127.0.0.1:8080".to_owned()),
            inference_upstream: parsed.host_port,
            inference_path_prefix: parsed.path_prefix,
            inference_tls_sni: parsed.tls_sni,
            persist,
            ui_path: lookup(WANAKU_UI_PATH).map(PathBuf::from),
            cors_origin: lookup(WANAKU_CORS_ORIGIN).unwrap_or_else(|| "*".to_owned()),
            forward_headers: parse_forward_headers(lookup(WANAKU_FORWARD_HEADERS).as_deref()),
            forward_healthcheck_interval: parse_healthcheck_interval(
                lookup(WANAKU_FORWARD_HEALTHCHECK_INTERVAL).as_deref(),
            ),
        }
    }
}

fn parse_persist_env(lookup: &mut impl FnMut(&str) -> Option<String>) -> Option<PersistEnv> {
    let backend = lookup(WANAKU_PERSIST_BACKEND).unwrap_or_else(|| "file".to_owned());
    (backend != "none").then(|| {
        let backend = if backend == "redb" {
            PersistBackend::Redb
        } else {
            PersistBackend::File
        };
        let dir = lookup(WANAKU_PERSIST_PATH).unwrap_or_else(|| {
            let home = lookup("HOME").unwrap_or_else(|| ".".to_owned());
            format!("{home}/.wanaku/server")
        });
        PersistEnv {
            dir: PathBuf::from(dir),
            backend,
        }
    })
}

fn parse_forward_headers(value: Option<&str>) -> Vec<String> {
    value
        .unwrap_or_default()
        .split(',')
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Parses the public MCP base URL from its raw env value.
///
/// Returns `None` when the value is absent, blank, not an HTTP(S) URL, or has
/// a query or fragment (callers append paths to it).
/// Removes trailing slashes so callers can append `/<namespace>/mcp`.
fn parse_mcp_public_url(raw: Option<&str>) -> Option<String> {
    let value = raw.map(str::trim).filter(|v| !v.is_empty())?;
    let has_host = value
        .strip_prefix("https://")
        .or_else(|| value.strip_prefix("http://"))
        .is_some_and(|rest| !rest.is_empty() && !rest.starts_with('/'));
    let plain = !value.contains(['?', '#']);
    (has_host && plain).then(|| value.trim_end_matches('/').to_owned())
}

/// Parses the forward health-check interval from its raw env value.
///
/// Returns `None` (loop disabled) when the value is `"0"` or explicitly
/// blank/whitespace. Falls back to the default interval when the value is
/// absent or cannot be parsed as a number of seconds.
fn parse_healthcheck_interval(raw: Option<&str>) -> Option<std::time::Duration> {
    let secs = match raw.map(str::trim) {
        None => DEFAULT_FORWARD_HEALTHCHECK_INTERVAL_SECS,
        Some("") => return None,
        Some(value) => value
            .parse::<u64>()
            .unwrap_or(DEFAULT_FORWARD_HEALTHCHECK_INTERVAL_SECS),
    };
    (secs > 0).then(|| std::time::Duration::from_secs(secs))
}

struct ParsedUpstream {
    host_port: String,
    path_prefix: String,
    tls_sni: Option<String>,
}

/// Accepts `host:port`, `http://host/path`, or `https://host:port/path`.
/// A path component, when present, is kept as a prefix to prepend to every
/// request forwarded to the upstream — it does not affect the authority
/// (host and port) used for the proxy's load-balancer endpoint.
fn parse_upstream(raw: &str) -> ParsedUpstream {
    let (host_and_rest, default_port, is_tls) = if let Some(rest) = raw.strip_prefix("https://") {
        (rest, "443", true)
    } else if let Some(rest) = raw.strip_prefix("http://") {
        (rest, "80", false)
    } else {
        return ParsedUpstream {
            host_port: raw.to_owned(),
            path_prefix: String::new(),
            tls_sni: None,
        };
    };

    let (authority, path) = split_path(host_and_rest);

    let (hostname, port) = split_authority(authority);
    let host_port = match port {
        Some(_) => authority.to_owned(),
        None => format!("{authority}:{default_port}"),
    };

    ParsedUpstream {
        host_port,
        path_prefix: path.to_owned(),
        tls_sni: if is_tls {
            Some(hostname.to_owned())
        } else {
            None
        },
    }
}

/// Splits `host[:port][/path]` into the authority and the path without a
/// trailing `/`.
fn split_path(host_and_rest: &str) -> (&str, &str) {
    match host_and_rest.find('/') {
        Some(i) => (
            &host_and_rest[..i],
            host_and_rest[i..].trim_end_matches('/'),
        ),
        None => (host_and_rest, ""),
    }
}

/// Splits an authority into a hostname and optional port, honoring IPv6
/// bracket notation (`[::1]:8443`) where a naive split on the first or
/// last `:` breaks.
fn split_authority(authority: &str) -> (&str, Option<&str>) {
    if let Some(bracket_end) = authority.find(']') {
        let host = &authority[..=bracket_end];
        return (host, authority[bracket_end + 1..].strip_prefix(':'));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::{AuthBoundary, PersistBackend, WanakuEnv};

    #[test]
    fn snapshot_uses_defaults_without_process_environment() {
        let config = WanakuEnv::from_lookup(|_| None);
        assert_eq!(config.mgmt_listen, "127.0.0.1:8080");
        assert_eq!(config.mcp_listen, "127.0.0.1:8081");
        assert_eq!(config.inference_listen, "127.0.0.1:8083");
        assert_eq!(config.a2a_listen, "127.0.0.1:8084");
        assert_eq!(config.inference_upstream, "127.0.0.1:11434");
        assert_eq!(config.cors_origin, "*");
        assert_eq!(config.auth_boundary, AuthBoundary::Unspecified);
        let persist = config.persist.map(|persist| (persist.backend, persist.dir));
        assert_eq!(
            persist,
            Some((PersistBackend::File, "./.wanaku/server".into()))
        );
    }

    #[test]
    fn snapshot_parses_explicit_values() {
        let values = std::collections::HashMap::from([
            ("WANAKU_MGMT_LISTEN", "[::1]:8080"),
            ("WANAKU_AUTH_BOUNDARY", "trusted_proxy"),
            ("WANAKU_PERSIST_BACKEND", "redb"),
            ("HOME", "/example"),
            ("WANAKU_INFERENCE_UPSTREAM", "https://example.com/api/"),
            ("WANAKU_FORWARD_HEADERS", "Authorization, , DPoP"),
            ("WANAKU_FORWARD_HEALTHCHECK_INTERVAL", ""),
        ]);
        let config = WanakuEnv::from_lookup(|key| values.get(key).copied().map(str::to_owned));
        assert_eq!(config.mgmt_listen, "[::1]:8080");
        assert_eq!(config.auth_boundary, AuthBoundary::TrustedProxy);
        assert_eq!(config.inference_path_prefix, "/api");
        assert_eq!(config.inference_tls_sni.as_deref(), Some("example.com"));
        assert_eq!(config.forward_headers, ["authorization", "dpop"]);
        assert_eq!(config.forward_healthcheck_interval, None);
        let persist = config.persist.map(|persist| (persist.backend, persist.dir));
        assert_eq!(
            persist,
            Some((PersistBackend::Redb, "/example/.wanaku/server".into()))
        );
    }

    #[test]
    fn development_boundary_requires_the_exact_value() {
        for (value, expected) in [
            (
                "public_unauthenticated_dev",
                AuthBoundary::PublicUnauthenticatedDev,
            ),
            ("true", AuthBoundary::Unspecified),
        ] {
            let config = WanakuEnv::from_lookup(|key| {
                (key == "WANAKU_AUTH_BOUNDARY").then(|| value.to_owned())
            });
            assert_eq!(config.auth_boundary, expected);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_healthcheck_interval, parse_mcp_public_url, parse_upstream};
    use std::time::Duration;

    #[test]
    fn mcp_public_url_is_unset_when_absent_or_blank() {
        assert_eq!(parse_mcp_public_url(None), None);
        assert_eq!(parse_mcp_public_url(Some("  ")), None);
    }

    #[test]
    fn mcp_public_url_strips_trailing_slashes() {
        assert_eq!(
            parse_mcp_public_url(Some(" https://mcp.example.com/ ")),
            Some("https://mcp.example.com".to_owned())
        );
        assert_eq!(
            parse_mcp_public_url(Some("http://10.0.0.5:30081/proxy//")),
            Some("http://10.0.0.5:30081/proxy".to_owned())
        );
    }

    #[test]
    fn mcp_public_url_rejects_non_http_values() {
        assert_eq!(parse_mcp_public_url(Some("mcp.example.com")), None);
        assert_eq!(parse_mcp_public_url(Some("ftp://mcp.example.com")), None);
        assert_eq!(parse_mcp_public_url(Some("https://")), None);
        assert_eq!(parse_mcp_public_url(Some("https:///path")), None);
        assert_eq!(parse_mcp_public_url(Some("https://h/p?x=1")), None);
        assert_eq!(parse_mcp_public_url(Some("https://h/p#frag")), None);
    }

    #[test]
    fn healthcheck_interval_defaults_when_absent() {
        assert_eq!(
            parse_healthcheck_interval(None),
            Some(Duration::from_secs(30))
        );
    }

    #[test]
    fn healthcheck_interval_parses_custom_value() {
        assert_eq!(
            parse_healthcheck_interval(Some("60")),
            Some(Duration::from_secs(60))
        );
    }

    #[test]
    fn healthcheck_interval_zero_disables() {
        assert_eq!(parse_healthcheck_interval(Some("0")), None);
    }

    #[test]
    fn healthcheck_interval_blank_disables() {
        assert_eq!(parse_healthcheck_interval(Some("")), None);
        assert_eq!(parse_healthcheck_interval(Some("   ")), None);
    }

    #[test]
    fn healthcheck_interval_invalid_falls_back_to_default() {
        assert_eq!(
            parse_healthcheck_interval(Some("abc")),
            Some(Duration::from_secs(30))
        );
    }

    #[test]
    fn bare_host_port_unchanged() {
        let p = parse_upstream("127.0.0.1:11434");
        assert_eq!(p.host_port, "127.0.0.1:11434");
        assert_eq!(p.path_prefix, "");
        assert!(p.tls_sni.is_none());
    }

    #[test]
    fn https_with_path() {
        let p = parse_upstream("https://openrouter.ai/api");
        assert_eq!(p.host_port, "openrouter.ai:443");
        assert_eq!(p.path_prefix, "/api");
        assert_eq!(p.tls_sni.as_deref(), Some("openrouter.ai"));
    }

    #[test]
    fn https_with_deep_path() {
        let p = parse_upstream("https://host.com/some/long/path");
        assert_eq!(p.host_port, "host.com:443");
        assert_eq!(p.path_prefix, "/some/long/path");
        assert_eq!(p.tls_sni.as_deref(), Some("host.com"));
    }

    #[test]
    fn https_with_port_and_path() {
        let p = parse_upstream("https://host.com:8443/v1");
        assert_eq!(p.host_port, "host.com:8443");
        assert_eq!(p.path_prefix, "/v1");
        assert_eq!(p.tls_sni.as_deref(), Some("host.com"));
    }

    #[test]
    fn https_with_trailing_slash_path() {
        let p = parse_upstream("https://host.com/api/");
        assert_eq!(p.path_prefix, "/api");
    }

    #[test]
    fn http_plain_no_tls() {
        let p = parse_upstream("http://localhost:11434");
        assert_eq!(p.host_port, "localhost:11434");
        assert_eq!(p.path_prefix, "");
        assert!(p.tls_sni.is_none());
    }

    #[test]
    fn http_no_port() {
        let p = parse_upstream("http://example.com");
        assert_eq!(p.host_port, "example.com:80");
        assert_eq!(p.path_prefix, "");
        assert!(p.tls_sni.is_none());
    }

    #[test]
    fn https_ipv6_with_port() {
        let p = parse_upstream("https://[::1]:8443/v1");
        assert_eq!(p.host_port, "[::1]:8443");
        assert_eq!(p.path_prefix, "/v1");
        assert_eq!(p.tls_sni.as_deref(), Some("[::1]"));
    }

    #[test]
    fn https_ipv6_no_port() {
        let p = parse_upstream("https://[::1]/v1");
        assert_eq!(p.host_port, "[::1]:443");
        assert_eq!(p.path_prefix, "/v1");
        assert_eq!(p.tls_sni.as_deref(), Some("[::1]"));
    }
}
