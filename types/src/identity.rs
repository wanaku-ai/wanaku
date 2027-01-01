//! Verified request identity and the trusted adapters that construct it.
//!
//! [`RequestIdentity`] has no public constructor. Only an adapter in this
//! module can create it, after the adapter checks that the request came
//! through a declared trust boundary. [`TrustedProxyAdapter`] is the first
//! adapter. A JWT verifier or an mTLS adapter can use the same type later.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::str::FromStr as _;

use base64::Engine as _;
use http::{HeaderMap, HeaderName, header::AUTHORIZATION};
use ipnet::IpNet;
use serde::Deserialize;
use serde_json::Value;

use crate::audit_redaction::AuditRedactor;
use crate::startup::AuthBoundary;

/// Name of the management API in `identity.required_listeners`.
pub const MANAGEMENT_LISTENER: &str = "management";

const USER_HEADER: &str = "x-forwarded-user";
const GROUPS_HEADER: &str = "x-forwarded-groups";

/// Headers that state who the caller is. Wanaku reads only `X-Forwarded-User`
/// and `X-Forwarded-Groups`, and removes all of them from every request.
const IDENTITY_HEADERS: [&str; 11] = [
    USER_HEADER,
    GROUPS_HEADER,
    "x-forwarded-email",
    "x-forwarded-preferred-username",
    "x-forwarded-access-token",
    "x-auth-request-user",
    "x-auth-request-groups",
    "x-auth-request-email",
    "x-auth-request-preferred-username",
    "x-auth-request-access-token",
    "x-auth-request-roles",
];

const MAX_VALUE_BYTES: usize = 256;
const MAX_ROLES: usize = 128;
const MAX_CLAIMS: usize = 16;
const MAX_CLAIM_BYTES: usize = 1024;

/// How the caller's identity was verified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthenticationMethod {
    /// A declared trusted proxy authenticated the caller.
    TrustedProxy,
}

impl AuthenticationMethod {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TrustedProxy => "trusted_proxy",
        }
    }
}

/// Verified identity of the caller of one request. It never holds a token.
///
/// The identity states who made the request. It grants no access by itself.
#[derive(Debug, Clone, PartialEq)]
pub struct RequestIdentity {
    issuer: String,
    subject: String,
    tenant: Option<String>,
    workload: Option<String>,
    roles: Vec<String>,
    method: AuthenticationMethod,
    claims: BTreeMap<String, Value>,
    actor: String,
}

impl RequestIdentity {
    /// The identity provider that the proxy trusts, from `identity.issuer`.
    #[must_use]
    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    /// The stable subject (`sub`) of the caller, from `X-Forwarded-User`.
    #[must_use]
    pub fn subject(&self) -> &str {
        &self.subject
    }

    /// The tenant or organization, from the `identity.tenant_claim` token claim.
    #[must_use]
    pub fn tenant(&self) -> Option<&str> {
        self.tenant.as_deref()
    }

    /// The agent or workload, from the `identity.workload_claim` token claim.
    #[must_use]
    pub fn workload(&self) -> Option<&str> {
        self.workload.as_deref()
    }

    /// The groups and roles, unchanged, from `X-Forwarded-Groups`.
    #[must_use]
    pub fn roles(&self) -> &[String] {
        &self.roles
    }

    #[must_use]
    pub const fn authentication_method(&self) -> AuthenticationMethod {
        self.method
    }

    /// The token claims that `identity.claims` selects.
    #[must_use]
    pub const fn claims(&self) -> &BTreeMap<String, Value> {
        &self.claims
    }

    /// The redacted `issuer#subject` label for audit events and revisions.
    ///
    /// Do not use it for authorization. Use [`Self::issuer`] and
    /// [`Self::subject`], which redaction does not change.
    #[must_use]
    pub fn actor(&self) -> &str {
        &self.actor
    }
}

/// The `identity` section of `wanaku.yaml`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdentityConfig {
    /// Issuer URL of the identity provider that the proxy trusts.
    pub issuer: String,
    /// Addresses or CIDR ranges of the proxies that can supply identity.
    pub trusted_proxies: Vec<String>,
    /// Listeners that reject each request without a verified identity.
    #[serde(default)]
    pub required_listeners: Vec<String>,
    /// Token claim that holds the tenant or organization.
    #[serde(default)]
    pub tenant_claim: Option<String>,
    /// Token claim that holds the agent or workload identifier.
    #[serde(default)]
    pub workload_claim: Option<String>,
    /// Additional token claims to copy into the identity.
    #[serde(default)]
    pub claims: Vec<String>,
}

/// Builds [`RequestIdentity`] from the headers that oauth2-proxy sets.
#[derive(Debug, Clone)]
pub struct TrustedProxyAdapter {
    config: IdentityConfig,
    proxies: Vec<IpNet>,
    redactor: AuditRedactor,
}

impl TrustedProxyAdapter {
    /// Read the `identity` section. Returns `None` when it is absent.
    ///
    /// # Errors
    ///
    /// Returns an error when the section is invalid, or when the deployment
    /// does not declare the trusted proxy boundary.
    pub fn from_config(
        root: Option<&serde_yaml::Value>,
        boundary: AuthBoundary,
    ) -> Result<Option<Self>, String> {
        let Some(section) = root.and_then(|root| root.get("identity")) else {
            return Ok(None);
        };
        let config: IdentityConfig = serde_yaml::from_value(section.clone())
            .map_err(|error| format!("invalid identity configuration: {error}"))?;
        if boundary != AuthBoundary::TrustedProxy {
            return Err(
                "invalid identity configuration: set WANAKU_AUTH_BOUNDARY=trusted_proxy".to_owned(),
            );
        }
        validate(&config).map_err(|error| format!("invalid identity configuration: {error}"))?;
        let proxies = parse_proxies(&config.trusted_proxies)
            .map_err(|error| format!("invalid identity configuration: {error}"))?;
        Ok(Some(Self {
            config,
            proxies,
            redactor: AuditRedactor::default(),
        }))
    }

    /// Apply the configured audit redaction rules to the actor label.
    #[must_use]
    pub fn with_redactor(mut self, redactor: AuditRedactor) -> Self {
        self.redactor = redactor;
        self
    }

    #[must_use]
    pub fn required_listeners(&self) -> &[String] {
        &self.config.required_listeners
    }

    #[must_use]
    pub fn requires(&self, listener: &str) -> bool {
        self.config
            .required_listeners
            .iter()
            .any(|name| name == listener)
    }

    /// Resolve the identity of one request.
    ///
    /// `peer` must be the TCP peer address, never a forwarded address. The
    /// result is `None` when the peer is not a trusted proxy, when the proxy
    /// supplied no user, or when the supplied values are ambiguous.
    #[must_use]
    pub fn resolve(&self, peer: Option<IpAddr>, headers: &HeaderMap) -> Option<RequestIdentity> {
        let peer = peer?.to_canonical();
        if !self.proxies.iter().any(|range| range.contains(&peer)) {
            return None;
        }
        match self.read_identity(headers) {
            Ok(identity) => identity,
            Err(reason) => {
                tracing::warn!(reason, "trusted proxy identity rejected");
                None
            }
        }
    }

    fn read_identity(&self, headers: &HeaderMap) -> Result<Option<RequestIdentity>, &'static str> {
        let Some(subject) = single_header(headers, USER_HEADER)? else {
            return Ok(None);
        };
        let subject = bounded(subject)?;
        let roles = parse_roles(single_header(headers, GROUPS_HEADER)?)?;
        let mut claims = self.token_claims(headers, &subject)?;
        let mut actor = format!("{}#{subject}", self.config.issuer);
        self.redactor.redact_string(&mut actor);
        Ok(Some(RequestIdentity {
            issuer: self.config.issuer.clone(),
            tenant: string_claim(&claims, self.config.tenant_claim.as_deref())?,
            workload: string_claim(&claims, self.config.workload_claim.as_deref())?,
            roles,
            method: AuthenticationMethod::TrustedProxy,
            claims: project(&mut claims, &self.config.claims)?,
            subject,
            actor,
        }))
    }

    /// Read the claims of the token that the proxy verified and forwarded.
    ///
    /// The adapter reads the token only when a claim is configured. It does
    /// not check the signature, because the proxy must overwrite the
    /// `Authorization` header with a token that it verified. A bearer value
    /// that is not a JWT, such as a provider API key, supplies no claims.
    fn token_claims(
        &self,
        headers: &HeaderMap,
        subject: &str,
    ) -> Result<serde_json::Map<String, Value>, &'static str> {
        let config = &self.config;
        if config.tenant_claim.is_none()
            && config.workload_claim.is_none()
            && config.claims.is_empty()
        {
            return Ok(serde_json::Map::new());
        }
        let Some(claims) = single_header(headers, AUTHORIZATION.as_str())?.and_then(jwt_payload)
        else {
            return Ok(serde_json::Map::new());
        };
        let matches =
            |name: &str, expected: &str| claims.get(name).and_then(Value::as_str) == Some(expected);
        if !matches("iss", &config.issuer) {
            return Err("token_issuer_mismatch");
        }
        if !matches("sub", subject) {
            return Err("token_subject_mismatch");
        }
        Ok(claims)
    }
}

/// Remove every identity header, also in its underscore spelling.
///
/// Call this after the adapter reads the headers, and for every peer, so that
/// no later component or upstream can read a caller-supplied value.
pub fn strip_identity_headers(headers: &mut HeaderMap) {
    for name in identity_header_names(headers) {
        headers.remove(name);
    }
}

/// The identity headers that are present in a request.
#[must_use]
pub fn identity_header_names(headers: &HeaderMap) -> Vec<HeaderName> {
    headers
        .keys()
        .filter(|name| IDENTITY_HEADERS.contains(&name.as_str().replace('_', "-").as_str()))
        .cloned()
        .collect()
}

fn validate(config: &IdentityConfig) -> Result<(), String> {
    // `#` separates the issuer from the subject in the actor label.
    if !config
        .issuer
        .parse::<http::Uri>()
        .is_ok_and(|uri| uri.host().is_some() && uri.scheme().is_some())
        || config.issuer.contains('#')
    {
        return Err("issuer must be an absolute URL without a fragment".to_owned());
    }
    if config.claims.len() > MAX_CLAIMS {
        return Err(format!("claims accepts at most {MAX_CLAIMS} names"));
    }
    let names = config.claims.iter();
    if names
        .chain(&config.tenant_claim)
        .chain(&config.workload_claim)
        .chain(&config.required_listeners)
        .any(|name| name.trim().is_empty())
    {
        return Err("claim and listener names must not be empty".to_owned());
    }
    Ok(())
}

fn parse_proxies(values: &[String]) -> Result<Vec<IpNet>, String> {
    if values.is_empty() {
        return Err("trusted_proxies must not be empty".to_owned());
    }
    values
        .iter()
        .map(|value| {
            let range = IpNet::from_str(value)
                .or_else(|_| IpAddr::from_str(value).map(IpNet::from))
                .map_err(|_| format!("'{value}' is not an IP address or CIDR range"))?;
            if range.prefix_len() == 0 {
                return Err(format!("'{value}' trusts every address"));
            }
            Ok(range)
        })
        .collect()
}

fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>, &'static str> {
    let mut values = headers.get_all(name).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err("duplicate_header");
    }
    std::str::from_utf8(value.as_bytes())
        .map(|value| Some(value.trim()).filter(|value| !value.is_empty()))
        .map_err(|_| "invalid_header_value")
}

fn bounded(value: &str) -> Result<String, &'static str> {
    if value.trim().is_empty() || value.len() > MAX_VALUE_BYTES || value.contains(char::is_control)
    {
        return Err("invalid_identity_value");
    }
    Ok(value.to_owned())
}

fn parse_roles(value: Option<&str>) -> Result<Vec<String>, &'static str> {
    let roles = value
        .into_iter()
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|role| !role.is_empty())
        .map(bounded)
        .collect::<Result<Vec<_>, _>>()?;
    if roles.len() > MAX_ROLES {
        return Err("too_many_roles");
    }
    Ok(roles)
}

fn jwt_payload(authorization: &str) -> Option<serde_json::Map<String, Value>> {
    let (scheme, token) = authorization.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let mut parts = token.trim().split('.');
    let (Some(_), Some(payload), Some(_), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    serde_json::from_slice(&payload).ok()
}

fn string_claim(
    claims: &serde_json::Map<String, Value>,
    name: Option<&str>,
) -> Result<Option<String>, &'static str> {
    match name.and_then(|name| claims.get(name)) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => bounded(value).map(Some),
        Some(_) => Err("unsupported_claim_type"),
    }
}

/// Move the selected claims out of the token. Accept scalars and string lists.
fn project(
    claims: &mut serde_json::Map<String, Value>,
    names: &[String],
) -> Result<BTreeMap<String, Value>, &'static str> {
    let mut projected = BTreeMap::new();
    for name in names {
        let Some(value) = claims.remove(name).filter(|value| !value.is_null()) else {
            continue;
        };
        let supported = match &value {
            Value::Array(items) => items.iter().all(Value::is_string),
            Value::Object(_) => false,
            _ => true,
        };
        if !supported {
            return Err("unsupported_claim_type");
        }
        if value.to_string().len() > MAX_CLAIM_BYTES {
            return Err("claim_too_large");
        }
        projected.insert(name.clone(), value);
    }
    Ok(projected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ISSUER: &str = "https://idp.example/realms/wanaku";
    const PROXY: &str = "192.0.2.10";

    fn adapter(extra: &str) -> TrustedProxyAdapter {
        config(&format!(
            "identity:\n  issuer: {ISSUER}\n  trusted_proxies: ['192.0.2.8/29', '2001:db8::1']\n{extra}"
        ))
        .unwrap()
        .unwrap()
    }

    fn config(yaml: &str) -> Result<Option<TrustedProxyAdapter>, String> {
        let root = serde_yaml::from_str(yaml).unwrap();
        TrustedProxyAdapter::from_config(Some(&root), AuthBoundary::TrustedProxy)
    }

    fn headers(values: &[(&str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in values {
            headers.append(HeaderName::from_str(name).unwrap(), value.parse().unwrap());
        }
        headers
    }

    fn bearer(claims: &Value) -> String {
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
        format!("Bearer e30.{encoded}.signature")
    }

    fn resolve(
        adapter: &TrustedProxyAdapter,
        peer: &str,
        values: &[(&str, &str)],
    ) -> Option<RequestIdentity> {
        adapter.resolve(Some(peer.parse().unwrap()), &headers(values))
    }

    #[test]
    fn trusted_proxy_headers_supply_the_identity() {
        let adapter = adapter("");
        let values = [
            ("x-forwarded-user", "user-1"),
            ("x-forwarded-groups", "role:admin,team-a"),
        ];
        for peer in [PROXY, "::ffff:192.0.2.10", "2001:db8::1"] {
            let identity = resolve(&adapter, peer, &values).unwrap();
            assert_eq!(identity.issuer(), ISSUER);
            assert_eq!(identity.subject(), "user-1");
            assert_eq!(identity.roles(), ["role:admin", "team-a"]);
            assert_eq!(identity.authentication_method().as_str(), "trusted_proxy");
            assert_eq!(identity.actor(), format!("{ISSUER}#user-1"));
            assert!(identity.tenant().is_none() && identity.workload().is_none());
            assert!(identity.claims().is_empty());
        }
    }

    #[test]
    fn untrusted_peers_cannot_supply_an_identity() {
        let adapter = adapter("");
        let values = [("x-forwarded-user", "user-1"), ("x-forwarded-for", PROXY)];
        assert!(resolve(&adapter, "192.0.2.16", &values).is_none());
        assert!(adapter.resolve(None, &headers(&values)).is_none());
    }

    #[test]
    fn missing_or_ambiguous_users_supply_no_identity() {
        let adapter = adapter("");
        let long = "x".repeat(MAX_VALUE_BYTES + 1);
        let many = vec!["r"; MAX_ROLES + 1].join(",");
        for values in [
            vec![],
            vec![
                ("x-auth-request-user", "forged"),
                ("x-forwarded-email", "a@b.c"),
            ],
            vec![("x-forwarded-user", " ")],
            vec![("x-forwarded-user", "a"), ("x-forwarded-user", "b")],
            vec![
                ("x-forwarded-user", "a"),
                ("x-forwarded-groups", "a"),
                ("x-forwarded-groups", "b"),
            ],
            vec![("x-forwarded-user", long.as_str())],
            vec![
                ("x-forwarded-user", "a"),
                ("x-forwarded-groups", many.as_str()),
            ],
        ] {
            assert!(resolve(&adapter, PROXY, &values).is_none(), "{values:?}");
        }
    }

    #[test]
    fn claims_are_projected_only_when_configured() {
        let token = bearer(&json!({
            "iss": ISSUER, "sub": "user-1", "org": "acme", "azp": "agent-7",
            "department": "finance", "regions": ["eu", "us"], "email": "a@b.c",
        }));
        let values = [("x-forwarded-user", "user-1"), ("authorization", &token)];
        let configured = adapter(
            "  tenant_claim: org\n  workload_claim: azp\n  claims: [department, regions, absent]",
        );
        let identity = resolve(&configured, PROXY, &values).unwrap();
        assert_eq!(identity.tenant(), Some("acme"));
        assert_eq!(identity.workload(), Some("agent-7"));
        assert_eq!(
            json!(identity.claims()),
            json!({"department": "finance", "regions": ["eu", "us"]})
        );

        let identity = resolve(&adapter(""), PROXY, &values).unwrap();
        assert!(identity.claims().is_empty() && identity.tenant().is_none());
    }

    #[test]
    fn conflicting_or_unbounded_claims_reject_the_identity() {
        let adapter = adapter("  tenant_claim: org\n  claims: [extra]");
        for claims in [
            json!({"iss": "https://other.example", "sub": "user-1"}),
            json!({"iss": ISSUER, "sub": "user-2"}),
            json!({"iss": ISSUER, "sub": "user-1", "org": 7}),
            json!({"iss": ISSUER, "sub": "user-1", "extra": {"nested": true}}),
            json!({"iss": ISSUER, "sub": "user-1", "extra": "x".repeat(MAX_CLAIM_BYTES)}),
        ] {
            let token = bearer(&claims);
            let values = [("x-forwarded-user", "user-1"), ("authorization", &token)];
            assert!(resolve(&adapter, PROXY, &values).is_none(), "{claims}");
        }
    }

    #[test]
    fn opaque_bearer_values_supply_no_claims() {
        let adapter = adapter("  tenant_claim: org");
        let values = [
            ("x-forwarded-user", "user-1"),
            ("authorization", "Bearer provider-api-key"),
        ];
        let identity = resolve(&adapter, PROXY, &values).unwrap();
        assert!(identity.tenant().is_none());
    }

    #[test]
    fn actor_label_follows_the_audit_redaction_rules() {
        let rules = crate::audit_redaction::AuditRedactionRules {
            credential_markers: vec!["user-1".to_owned()],
            ..Default::default()
        };
        let adapter = adapter("").with_redactor(AuditRedactor::new(rules, Vec::new(), 1024));
        let identity = resolve(&adapter, PROXY, &[("x-forwarded-user", "user-1")]).unwrap();
        assert_eq!(identity.actor(), "[REDACTED]");
        assert_eq!(identity.subject(), "user-1");
    }

    #[test]
    fn identity_headers_are_removed_in_every_spelling() {
        let mut headers = headers(&[
            ("X-Forwarded-User", "a"),
            ("x_forwarded_groups", "b"),
            ("X-Auth-Request-Email", "c"),
            ("x-forwarded-host", "kept"),
            ("authorization", "kept"),
        ]);
        strip_identity_headers(&mut headers);
        let mut names: Vec<_> = headers.keys().map(HeaderName::as_str).collect();
        names.sort_unstable();
        assert_eq!(names, ["authorization", "x-forwarded-host"]);
    }

    #[test]
    fn invalid_configuration_is_rejected() {
        let valid = format!("issuer: {ISSUER}");
        for section in [
            format!("{{{valid}}}"),
            format!("{{{valid}, trusted_proxies: []}}"),
            format!("{{{valid}, trusted_proxies: [proxy.example]}}"),
            format!("{{{valid}, trusted_proxies: ['0.0.0.0/0']}}"),
            format!("{{{valid}, trusted_proxies: [{PROXY}], claims: ['']}}"),
            format!("{{{valid}, trusted_proxies: [{PROXY}], unknown: 1}}"),
            format!("{{issuer: '', trusted_proxies: [{PROXY}]}}"),
            format!("{{issuer: 'https://idp.example/#a', trusted_proxies: [{PROXY}]}}"),
        ] {
            assert!(
                config(&format!("identity: {section}")).is_err(),
                "{section}"
            );
        }
        assert!(config("forwards: []").unwrap().is_none());
    }

    #[test]
    fn configuration_requires_the_declared_boundary() {
        let root = serde_yaml::from_str(&format!(
            "identity: {{issuer: '{ISSUER}', trusted_proxies: ['{PROXY}']}}"
        ))
        .unwrap();
        for boundary in [
            AuthBoundary::Unspecified,
            AuthBoundary::PublicUnauthenticatedDev,
        ] {
            let error = TrustedProxyAdapter::from_config(Some(&root), boundary).unwrap_err();
            assert!(error.contains("WANAKU_AUTH_BOUNDARY"), "{error}");
        }
    }
}
