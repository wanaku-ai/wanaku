//! Convert the effective Praxis HTTP configuration to startup validation inputs.

use std::collections::{HashMap, HashSet};

use praxis_core::config::{ChainRef, Config, FilterEntry, ProtocolKind};
use serde::Deserialize as _;
use wanaku_types::config::WanakuEnv;
use wanaku_types::startup::{AuthBoundary, ListenerSettings, StartupDiagnostic, validate_startup};

type Chains<'a> = HashMap<&'a str, &'a [FilterEntry]>;

/// Check management and the HTTP listeners registered by the Wanaku binary.
#[must_use]
pub fn validate_listeners<'a>(
    config: &'a Config,
    env: &'a WanakuEnv,
) -> Vec<StartupDiagnostic<'a>> {
    let chains: Chains<'_> = config
        .filter_chains
        .iter()
        .map(|chain| (chain.name.as_str(), chain.filters.as_slice()))
        .collect();
    let response_allows_any_origin = env.cors_origin.trim_matches([' ', '\t']) == "*";
    let management = ListenerSettings {
        name: "wanaku-management",
        address: &env.mgmt_listen,
        allows_any_cors_origin: response_allows_any_origin,
    };
    let listeners = config
        .listeners
        .iter()
        .filter(|listener| listener.protocol == ProtocolKind::Http)
        .map(|listener| {
            let mut seen = HashSet::new();
            ListenerSettings {
                name: &listener.name,
                address: &listener.address,
                allows_any_cors_origin: listener.filter_chains.iter().any(|name| {
                    chain_allows_any_origin(name, &chains, response_allows_any_origin, &mut seen)
                }),
            }
        });
    validate_startup(
        std::iter::once(management).chain(listeners),
        env.auth_boundary,
    )
}

/// Refuse listeners that are not provably loopback when no authentication boundary is declared.
///
/// # Errors
///
/// Returns a message that names each undeclared listener and the accepted settings.
pub fn require_declared_boundary(
    diagnostics: &[StartupDiagnostic<'_>],
    boundary: AuthBoundary,
) -> Result<(), String> {
    if boundary != AuthBoundary::Unspecified {
        return Ok(());
    }
    let undeclared: Vec<_> = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.code.requires_declaration())
        .map(|diagnostic| format!("{} ({})", diagnostic.listener, diagnostic.address))
        .collect();
    if undeclared.is_empty() {
        return Ok(());
    }
    Err(format!(
        "listeners without a declared authentication boundary: {}. \
         Bind them to a loopback IP address such as 127.0.0.1, or set WANAKU_AUTH_BOUNDARY to \
         'trusted_proxy' (only an authenticating proxy can reach them) or \
         'public_unauthenticated_dev' (unauthenticated development access)",
        undeclared.join(", ")
    ))
}

fn chain_allows_any_origin<'a>(
    name: &str,
    chains: &Chains<'a>,
    response_allows_any_origin: bool,
    seen: &mut HashSet<&'a str>,
) -> bool {
    chains.get_key_value(name).is_some_and(|(&name, filters)| {
        seen.insert(name)
            && filters_allow_any_origin(filters, chains, response_allows_any_origin, seen)
    })
}

fn filters_allow_any_origin<'a>(
    filters: &[FilterEntry],
    chains: &Chains<'a>,
    response_allows_any_origin: bool,
    seen: &mut HashSet<&'a str>,
) -> bool {
    filters.iter().any(|filter| {
        filter_allows_any_origin(filter, chains, response_allows_any_origin, seen)
            || filter
                .branch_chains
                .iter()
                .flatten()
                .flat_map(|branch| &branch.chains)
                .any(|chain| match chain {
                    ChainRef::Named(name) => {
                        chain_allows_any_origin(name, chains, response_allows_any_origin, seen)
                    }
                    ChainRef::Inline { filters, .. } => {
                        filters_allow_any_origin(filters, chains, response_allows_any_origin, seen)
                    }
                })
    })
}

fn filter_allows_any_origin<'a>(
    filter: &FilterEntry,
    chains: &Chains<'a>,
    response_allows_any_origin: bool,
    seen: &mut HashSet<&'a str>,
) -> bool {
    match filter.filter_type.as_str() {
        "cors" => filter
            .config
            .get("allow_origins")
            .and_then(serde_yaml::Value::as_sequence)
            .is_some_and(|origins| origins.iter().any(|origin| origin.as_str() == Some("*"))),
        "static_response" => static_response_allows_any_origin(&filter.config),
        "iterative_request_router" => filter
            .config
            .get("steps")
            .and_then(serde_yaml::Value::as_sequence)
            .into_iter()
            .flatten()
            .filter_map(|step| step.get("filters"))
            .filter_map(|entries| Vec::<FilterEntry>::deserialize(entries).ok())
            .any(|entries| {
                filters_allow_any_origin(&entries, chains, response_allows_any_origin, seen)
            }),
        // Wanaku filters can emit synthetic responses independent of the CORS chain.
        name if name.starts_with("wanaku_")
            && !matches!(name, "wanaku_intercept" | "wanaku_mcp_id") =>
        {
            response_allows_any_origin
        }
        _ => false,
    }
}

fn static_response_allows_any_origin(config: &serde_yaml::Value) -> bool {
    config
        .get("headers")
        .and_then(serde_yaml::Value::as_sequence)
        .is_some_and(|headers| {
            headers.iter().any(|header| {
                header
                    .get("name")
                    .and_then(serde_yaml::Value::as_str)
                    .is_some_and(|name| name.eq_ignore_ascii_case("access-control-allow-origin"))
                    && header
                        .get("value")
                        .and_then(serde_yaml::Value::as_str)
                        .is_some_and(|value| value.trim_matches([' ', '\t']) == "*")
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use wanaku_types::startup::StartupCode;

    #[test]
    fn custom_static_response_warns_only_for_wildcard_cors() {
        let mut env = WanakuEnv::from_lookup(|_| None);
        env.auth_boundary = AuthBoundary::TrustedProxy;
        env.cors_origin = "https://example.com".to_owned();
        for (value, expected) in [(" * ", true), ("https://example.com", false)] {
            let config = Config::from_yaml(&format!(
                r#"
listeners:
  - {{name: static, address: "127.0.0.1:9001", filter_chains: [response]}}
filter_chains:
  - name: response
    filters:
      - filter: static_response
        status: 200
        headers:
          - {{name: X-Example, value: "*"}}
          - {{name: Access-Control-Allow-Origin, value: "{value}"}}
"#
            ))
            .unwrap();
            let diagnostics: Vec<_> = expected
                .then_some(StartupDiagnostic {
                    code: StartupCode::WildcardCorsWithTrustedProxy,
                    listener: "static",
                    address: "127.0.0.1:9001",
                })
                .into_iter()
                .collect();
            assert_eq!(validate_listeners(&config, &env), diagnostics);
        }
    }

    #[test]
    fn embedded_defaults_start_without_a_declaration() {
        let env = WanakuEnv::from_lookup(|_| None);
        let config = Config::load_from(None, &crate::embedded_config(&env)).unwrap();
        assert_eq!(config.listeners.len(), 3);
        let diagnostics = validate_listeners(&config, &env);
        assert_eq!(diagnostics, []);
        assert_eq!(
            require_declared_boundary(&diagnostics, env.auth_boundary),
            Ok(())
        );
    }

    /// The bind addresses that the container image sets.
    fn wildcard_binds_env(boundary: Option<&str>) -> WanakuEnv {
        WanakuEnv::from_lookup(|key| match key {
            "WANAKU_MGMT_LISTEN" => Some("0.0.0.0:8080".to_owned()),
            "WANAKU_MCP_LISTEN" => Some("0.0.0.0:8081".to_owned()),
            "WANAKU_INFERENCE_LISTEN" => Some("0.0.0.0:8083".to_owned()),
            "WANAKU_A2A_LISTEN" => Some("0.0.0.0:8084".to_owned()),
            "WANAKU_AUTH_BOUNDARY" => boundary.map(str::to_owned),
            _ => None,
        })
    }

    #[test]
    fn wildcard_binds_start_only_with_a_known_declaration() {
        for (boundary, accepted) in [
            (None, false),
            (Some("true"), false),
            (Some("trusted_proxy"), true),
            (Some("public_unauthenticated_dev"), true),
        ] {
            let env = wildcard_binds_env(boundary);
            let config = Config::load_from(None, &crate::embedded_config(&env)).unwrap();
            let result =
                require_declared_boundary(&validate_listeners(&config, &env), env.auth_boundary);
            assert_eq!(result.is_ok(), accepted, "{boundary:?}");
        }
    }

    #[test]
    fn management_bind_that_is_not_a_loopback_ip_needs_a_declaration() {
        // The bind layer resolves names itself, so an unclassified address must not start.
        for address in ["node.example:8080", "my_host:8080", "a..b:8080"] {
            let mut env = WanakuEnv::from_lookup(|_| None);
            env.mgmt_listen = address.to_owned();
            let config = Config::load_from(None, &crate::embedded_config(&env)).unwrap();
            let diagnostics = validate_listeners(&config, &env);
            let error = require_declared_boundary(&diagnostics, env.auth_boundary).unwrap_err();
            assert!(
                error.contains(&format!("wanaku-management ({address})")),
                "{error}"
            );

            env.auth_boundary = AuthBoundary::TrustedProxy;
            let diagnostics = validate_listeners(&config, &env);
            assert_eq!(
                require_declared_boundary(&diagnostics, env.auth_boundary),
                Ok(())
            );
        }
    }

    #[test]
    fn embedded_listen_overrides_are_reported_without_a_declaration() {
        let env = wildcard_binds_env(None);
        let config = Config::load_from(None, &crate::embedded_config(&env)).unwrap();
        let diagnostics = validate_listeners(&config, &env);
        let listeners: Vec<_> = diagnostics
            .iter()
            .map(|d| (d.listener, d.address))
            .collect();
        assert_eq!(
            listeners,
            [
                ("wanaku-management", "0.0.0.0:8080"),
                ("mcp", "0.0.0.0:8081"),
                ("inference", "0.0.0.0:8083"),
                ("a2a", "0.0.0.0:8084"),
            ]
        );
        assert!(
            diagnostics
                .iter()
                .all(|d| d.code == StartupCode::UnacknowledgedNonLoopback)
        );
    }

    /// Two listeners whose chains attach CORS: one directly, one inside a router step.
    const CUSTOM_CORS_PIPELINE: &str = r#"
listeners:
  - name: custom-mcp
    address: "[::]:9001"
    filter_chains: [mcp-chain]
  - name: custom-inference
    address: "127.0.0.1:9003"
    filter_chains: [inference-chain]
filter_chains:
  - name: mcp-chain
    filters:
      - filter: cors
        allow_origins: ["https://example.com"]
      - filter: wanaku_mcp_init
  - name: inference-chain
    filters:
      - filter: iterative_request_router
        initial_step: inference
        steps:
          - name: inference
            filters:
              - filter: cors
                allow_origins: ["*"]
"#;

    fn trusted_proxy_env() -> WanakuEnv {
        WanakuEnv::from_lookup(|key| match key {
            "WANAKU_AUTH_BOUNDARY" => Some("trusted_proxy".to_owned()),
            "WANAKU_MGMT_LISTEN" => Some("[::1]:9000".to_owned()),
            _ => None,
        })
    }

    /// With the default `*` response origin, every listener reports wildcard CORS.
    fn assert_wildcard_cors_on_every_listener(diagnostics: &[StartupDiagnostic<'_>]) {
        let listeners: Vec<_> = diagnostics.iter().map(|d| d.listener).collect();
        assert_eq!(
            listeners,
            ["wanaku-management", "custom-mcp", "custom-inference"]
        );
        assert!(
            diagnostics
                .iter()
                .all(|d| d.code == StartupCode::WildcardCorsWithTrustedProxy)
        );
    }

    #[test]
    fn custom_file_uses_attached_cors_and_wanaku_response_origins() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), CUSTOM_CORS_PIPELINE).unwrap();
        let mut env = trusted_proxy_env();
        let config =
            crate::load_config_with_env(Some(file.path().to_str().unwrap()), &env).unwrap();
        assert_wildcard_cors_on_every_listener(&validate_listeners(&config, &env));

        env.cors_origin = "https://example.com".to_owned();
        assert_eq!(
            validate_listeners(&config, &env),
            [StartupDiagnostic {
                code: StartupCode::WildcardCorsWithTrustedProxy,
                listener: "custom-inference",
                address: "127.0.0.1:9003",
            }]
        );
        env.auth_boundary = AuthBoundary::Unspecified;
        assert_eq!(
            validate_listeners(&config, &env),
            [StartupDiagnostic {
                code: StartupCode::UnacknowledgedNonLoopback,
                listener: "custom-mcp",
                address: "[::]:9001",
            }]
        );
    }
}
