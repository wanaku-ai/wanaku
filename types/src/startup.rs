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
    // Leave name resolution and platform-specific hostname support to the bind layer.
    !host.trim_end_matches('.').is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        && port.parse::<u16>().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_bind_addresses_without_dns() {
        use StartupCode::{
            InvalidListenerAddress, UnacknowledgedHostnameBind, UnacknowledgedNonLoopback,
        };

        for (address, expected) in [
            ("127.0.0.1:8080", None),
            ("[::1]:8080", None),
            ("[::ffff:127.0.0.1]:8080", None),
            ("0.0.0.0:8080", Some(UnacknowledgedNonLoopback)),
            ("[::]:8080", Some(UnacknowledgedNonLoopback)),
            ("192.0.2.1:8080", Some(UnacknowledgedNonLoopback)),
            ("[2001:db8::1]:8080", Some(UnacknowledgedNonLoopback)),
            ("localhost:8080", Some(UnacknowledgedHostnameBind)),
            ("127.0.0.1", Some(InvalidListenerAddress)),
            ("0.0.0.0:65536", Some(InvalidListenerAddress)),
            ("[::1:8080", Some(InvalidListenerAddress)),
            ("https://example.com:8080", Some(InvalidListenerAddress)),
        ] {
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
