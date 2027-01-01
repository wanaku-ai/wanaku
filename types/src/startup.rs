//! Pure startup checks for HTTP listener exposure.

use std::net::SocketAddr;

/// Deployment-wide operator declaration. It grants no trust to request identity.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AuthBoundary {
    #[default]
    Unspecified,
    TrustedProxy,
    PublicUnauthenticatedDev,
}

/// An effective HTTP listener and whether it can allow all CORS origins.
pub struct ListenerSettings<'a> {
    pub name: &'a str,
    pub address: &'a str,
    pub allows_any_cors_origin: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupCode {
    InvalidListenerAddress,
    UnacknowledgedNonLoopback,
    UnacknowledgedHostnameBind,
    WildcardCorsWithTrustedProxy,
}

impl StartupCode {
    /// Stable machine-readable diagnostic code.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidListenerAddress => "invalid_listener_address",
            Self::UnacknowledgedNonLoopback => "unacknowledged_non_loopback",
            Self::UnacknowledgedHostnameBind => "unacknowledged_hostname_bind",
            Self::WildcardCorsWithTrustedProxy => "wildcard_cors_with_trusted_proxy",
        }
    }

    /// Whether startup must stop until the operator declares an authentication boundary.
    /// An address that cannot be classified counts as exposed: the bind layer can still accept it.
    #[must_use]
    pub const fn requires_declaration(self) -> bool {
        matches!(
            self,
            Self::InvalidListenerAddress
                | Self::UnacknowledgedNonLoopback
                | Self::UnacknowledgedHostnameBind
        )
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct StartupDiagnostic<'a> {
    pub code: StartupCode,
    pub listener: &'a str,
    pub address: &'a str,
}

/// Check effective listeners without resolving hostnames or inspecting the deployment.
#[must_use]
pub fn validate_startup<'a>(
    listeners: impl IntoIterator<Item = ListenerSettings<'a>>,
    boundary: AuthBoundary,
) -> Vec<StartupDiagnostic<'a>> {
    listeners
        .into_iter()
        .flat_map(|listener| {
            let address_code = address_diagnostic(listener.address, boundary);
            let cors_code = (boundary == AuthBoundary::TrustedProxy
                && listener.allows_any_cors_origin)
                .then_some(StartupCode::WildcardCorsWithTrustedProxy);
            [address_code, cors_code]
                .into_iter()
                .flatten()
                .map(move |code| StartupDiagnostic {
                    code,
                    listener: listener.name,
                    address: listener.address,
                })
        })
        .collect()
}

fn address_diagnostic(address: &str, boundary: AuthBoundary) -> Option<StartupCode> {
    let undeclared = boundary == AuthBoundary::Unspecified;
    match address.parse::<SocketAddr>() {
        Ok(address) if undeclared && !address.ip().to_canonical().is_loopback() => {
            Some(StartupCode::UnacknowledgedNonLoopback)
        }
        Ok(_) => None,
        Err(_) if is_hostname_bind(address) => {
            undeclared.then_some(StartupCode::UnacknowledgedHostnameBind)
        }
        Err(_) => Some(StartupCode::InvalidListenerAddress),
    }
}

fn is_hostname_bind(address: &str) -> bool {
    let Some((host, port)) = address.rsplit_once(':') else {
        return false;
    };
    let host = host.strip_suffix('.').unwrap_or(host);
    host.len() <= 253
        && host.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    // Resolvers accept underscores, for example in container names.
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        })
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each bind address with the diagnostic it gets without a boundary declaration.
    const BIND_CASES: [(&str, Option<StartupCode>); 14] = {
        use StartupCode::{
            InvalidListenerAddress, UnacknowledgedHostnameBind, UnacknowledgedNonLoopback,
        };
        [
            ("127.0.0.1:8080", None),
            ("[::1]:8080", None),
            ("[::ffff:127.0.0.1]:8080", None),
            ("0.0.0.0:8080", Some(UnacknowledgedNonLoopback)),
            ("[::]:8080", Some(UnacknowledgedNonLoopback)),
            ("192.0.2.1:8080", Some(UnacknowledgedNonLoopback)),
            ("[2001:db8::1]:8080", Some(UnacknowledgedNonLoopback)),
            ("localhost:8080", Some(UnacknowledgedHostnameBind)),
            ("node-1.example.:8080", Some(UnacknowledgedHostnameBind)),
            ("my_host:8080", Some(UnacknowledgedHostnameBind)),
            ("127.0.0.1", Some(InvalidListenerAddress)),
            ("0.0.0.0:65536", Some(InvalidListenerAddress)),
            ("[::1:8080", Some(InvalidListenerAddress)),
            ("https://example.com:8080", Some(InvalidListenerAddress)),
        ]
    };

    #[test]
    fn checks_bind_addresses_without_dns() {
        for (address, expected) in BIND_CASES {
            let diagnostics = validate_startup(
                [ListenerSettings {
                    name: "example",
                    address,
                    allows_any_cors_origin: true,
                }],
                AuthBoundary::Unspecified,
            );
            let expected: Vec<_> = expected
                .into_iter()
                .map(|code| StartupDiagnostic {
                    code,
                    listener: "example",
                    address,
                })
                .collect();
            assert_eq!(diagnostics, expected, "{address}");
        }
    }

    #[test]
    fn boundary_declarations_do_not_acknowledge_malformed_hostname_binds() {
        for boundary in [
            AuthBoundary::Unspecified,
            AuthBoundary::TrustedProxy,
            AuthBoundary::PublicUnauthenticatedDev,
        ] {
            for address in ["a..b:8080", "localhost:+8080", "a..:8080", "-node:8080"] {
                let diagnostics = validate_startup(
                    [ListenerSettings {
                        name: "management",
                        address,
                        allows_any_cors_origin: false,
                    }],
                    boundary,
                );
                assert_eq!(
                    diagnostics,
                    [StartupDiagnostic {
                        code: StartupCode::InvalidListenerAddress,
                        listener: "management",
                        address,
                    }]
                );
            }
        }
    }

    #[test]
    fn declarations_acknowledge_exposure_but_keep_address_checks() {
        for boundary in [
            AuthBoundary::TrustedProxy,
            AuthBoundary::PublicUnauthenticatedDev,
        ] {
            let diagnostics = validate_startup(
                [
                    ListenerSettings {
                        name: "inference",
                        address: "[::]:8083",
                        allows_any_cors_origin: false,
                    },
                    ListenerSettings {
                        name: "management",
                        address: "bad",
                        allows_any_cors_origin: false,
                    },
                ],
                boundary,
            );
            assert_eq!(
                diagnostics,
                [StartupDiagnostic {
                    code: StartupCode::InvalidListenerAddress,
                    listener: "management",
                    address: "bad",
                }]
            );
        }
    }

    #[test]
    fn wildcard_cors_warns_with_proxy_declaration_even_on_loopback() {
        for (boundary, expected) in [
            (
                AuthBoundary::TrustedProxy,
                Some(StartupCode::WildcardCorsWithTrustedProxy),
            ),
            (AuthBoundary::PublicUnauthenticatedDev, None),
        ] {
            let diagnostics = validate_startup(
                [ListenerSettings {
                    name: "mcp",
                    address: "127.0.0.1:8081",
                    allows_any_cors_origin: true,
                }],
                boundary,
            );
            assert_eq!(
                diagnostics.iter().map(|diagnostic| diagnostic.code).next(),
                expected
            );
        }
    }
}
