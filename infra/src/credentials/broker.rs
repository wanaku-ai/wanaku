//! The credential broker: the single just-in-time resolution + injection path.
//!
//! The broker enforces scope, resolves opaque secret references through the
//! resolver registry (with a single-flight guard per complete cache key),
//! honors expiry/TTL caching rules, and produces redacted audit metadata. It is
//! the one path used by discovery, refresh, tool calls, resource reads, and
//! prompt retrieval.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use time::OffsetDateTime;

use super::cache::{CacheKey, CredentialCache, effective_expiry};
use wanaku_types::credentials::binding::{
    BindingError, CredentialBinding, CredentialPurpose, UseScope,
};
use wanaku_types::credentials::injection::{CredentialHeader, InjectionError};
use wanaku_types::credentials::resolver::{
    ResolutionContext, ResolvedSecret, ResolverError, ResolverRegistry, SecretRef,
};
use wanaku_types::credentials::secret::SecretMaterial;

/// The categorized outcome of a brokerage attempt (for audit; no secrets).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolutionOutcome {
    /// Credential(s) served from cache.
    CacheHit,
    /// Credential(s) freshly resolved.
    Resolved,
    /// The request was denied by scope enforcement before resolution.
    Denied,
    /// Resolution or injection failed.
    Failed,
}

impl ResolutionOutcome {
    /// A stable, non-secret string form for audit records.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::CacheHit => "cache_hit",
            Self::Resolved => "resolved",
            Self::Denied => "denied",
            Self::Failed => "failed",
        }
    }
}

/// The category of expiry that governed caching (for audit; no secrets).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpiryCategory {
    /// Not cached (no resolver expiry and no binding TTL).
    NotCached,
    /// Cached using resolver-supplied expiry.
    ResolverProvided,
    /// Cached using an explicit binding TTL.
    BindingTtl,
    /// Cached using the earlier of resolver expiry and binding TTL.
    Earliest,
}

impl ExpiryCategory {
    /// A stable, non-secret string form for audit records.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::NotCached => "not_cached",
            Self::ResolverProvided => "resolver_provided",
            Self::BindingTtl => "binding_ttl",
            Self::Earliest => "earliest",
        }
    }
}

/// Redacted, secret-free metadata about a brokerage attempt, suitable for audit
/// events, structured logs, and metrics. It never contains a secret reference
/// path or a resolved credential value.
#[derive(Debug, Clone)]
pub struct CredentialAuditRecord {
    /// Credential binding identifier.
    pub binding_id: String,
    /// Binding revision.
    pub binding_revision: u64,
    /// Resolver types (schemes) involved.
    pub resolver_types: Vec<String>,
    /// The resolution outcome.
    pub outcome: ResolutionOutcome,
    /// The injection mechanism (type only).
    pub mechanism: String,
    /// The forward identifier.
    pub forward_id: String,
    /// The normalized upstream origin.
    pub upstream_origin: String,
    /// The credential purpose.
    pub purpose: CredentialPurpose,
    /// The expiry category that governed caching.
    pub expiry_category: ExpiryCategory,
    /// A stable failure reason code, when the outcome was denied or failed.
    pub failure_reason: Option<String>,
    /// The redacted label of the verified caller, when the request has one.
    pub actor: Option<String>,
}

impl CredentialAuditRecord {
    /// Reason code: the forward referenced a binding that is not registered.
    pub const REASON_BINDING_NOT_FOUND: &'static str = "binding_not_found";
    /// Reason code: a client-forwarded header collided with a managed header.
    pub const REASON_HEADER_COLLISION: &'static str = "header_collision";
    /// Reason code: the credential broker was unavailable.
    pub const REASON_BROKER_UNAVAILABLE: &'static str = "broker_unavailable";
    /// Reason code: the registry was unavailable during binding resolution.
    pub const REASON_REGISTRY_UNAVAILABLE: &'static str = "registry_unavailable";
    /// Reason code: a brokered credential produced an invalid header value.
    pub const REASON_INVALID_HEADER_VALUE: &'static str = "invalid_header_value";

    /// Build a redacted `Denied` record for a fail-closed rejection that happens
    /// before the broker runs (missing binding, header collision, or an
    /// unavailable dependency). Only non-secret identifiers are known at these
    /// sites, so the binding revision, resolver types, mechanism, and origin are
    /// left empty.
    #[must_use]
    pub fn denial(
        binding_id: &str,
        forward_id: &str,
        purpose: CredentialPurpose,
        reason_code: &str,
    ) -> Self {
        Self {
            binding_id: binding_id.to_owned(),
            binding_revision: 0,
            resolver_types: Vec::new(),
            outcome: ResolutionOutcome::Denied,
            mechanism: String::new(),
            forward_id: forward_id.to_owned(),
            upstream_origin: String::new(),
            purpose,
            expiry_category: ExpiryCategory::NotCached,
            failure_reason: Some(reason_code.to_owned()),
            actor: None,
        }
    }
}

/// A successfully brokered credential: injectable headers plus audit metadata.
pub struct BrokeredCredential {
    /// The credential header(s) to inject at the transport boundary.
    pub headers: Vec<CredentialHeader>,
    /// The raw resolved secret material used to build the headers.
    ///
    /// Retained so the caller can redact any occurrence of a secret (not just
    /// the wrapped header value) from upstream responses and errors before they
    /// reach the agent or the logs. Never serialize or log this field.
    pub redaction_material: Vec<SecretMaterial>,
    /// Redacted audit metadata.
    pub audit: CredentialAuditRecord,
}

impl std::fmt::Debug for BrokeredCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // redaction_material is intentionally omitted: it holds raw secrets and
        // must never appear in logs or debug output.
        f.debug_struct("BrokeredCredential")
            .field("headers", &self.headers)
            .field("audit", &self.audit)
            .finish_non_exhaustive()
    }
}

/// The categorized cause of a brokerage failure.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum BrokerErrorKind {
    /// Scope enforcement rejected the request before resolution.
    #[error(transparent)]
    Binding(#[from] BindingError),
    /// A resolver failed.
    #[error(transparent)]
    Resolver(#[from] ResolverError),
    /// Injection construction failed.
    #[error(transparent)]
    Injection(#[from] InjectionError),
}

impl BrokerErrorKind {
    /// A stable, non-secret failure reason code for audit records.
    #[must_use]
    pub fn reason_code(&self) -> String {
        match self {
            Self::Binding(BindingError::ForwardMismatch) => "forward_mismatch",
            Self::Binding(BindingError::OriginMismatch) => "origin_mismatch",
            Self::Binding(BindingError::PurposeNotAllowed) => "purpose_not_allowed",
            Self::Binding(BindingError::RestrictionViolation) => "restriction_violation",
            Self::Binding(BindingError::InvalidInjection(_)) => "invalid_injection",
            Self::Binding(BindingError::SecretArityMismatch) => "secret_arity_mismatch",
            Self::Resolver(ResolverError::UnknownScheme(_)) => "unknown_resolver_scheme",
            Self::Resolver(ResolverError::NotFound) => "secret_not_found",
            Self::Resolver(ResolverError::InvalidReference) => "invalid_secret_reference",
            Self::Resolver(ResolverError::Unavailable) => "resolver_unavailable",
            Self::Resolver(ResolverError::Malformed) => "secret_malformed",
            Self::Injection(_) => "injection_failure",
        }
        .to_owned()
    }
}

/// A brokerage failure carrying redacted audit metadata.
#[derive(Debug, thiserror::Error)]
#[error("credential brokerage failed: {kind}")]
pub struct BrokerError {
    /// The categorized cause.
    pub kind: BrokerErrorKind,
    /// Redacted audit metadata describing the failed attempt.
    pub audit: CredentialAuditRecord,
}

/// The just-in-time credential broker.
pub struct CredentialBroker {
    resolvers: ResolverRegistry,
    cache: CredentialCache,
    inflight: Mutex<HashMap<CacheKey, Arc<tokio::sync::Mutex<()>>>>,
}

impl CredentialBroker {
    /// Create a broker over the given resolver registry.
    #[must_use]
    pub fn new(resolvers: ResolverRegistry) -> Self {
        Self {
            resolvers,
            cache: CredentialCache::new(),
            inflight: Mutex::new(HashMap::new()),
        }
    }

    /// Access the underlying cache (for invalidation on forward/binding change).
    #[must_use]
    pub const fn cache(&self) -> &CredentialCache {
        &self.cache
    }

    /// Resolve and inject credentials for a binding, enforcing scope, expiry,
    /// and single-flight resolution. This is the single brokerage path.
    ///
    /// `forward_id` and `address` are the *already resolved and validated*
    /// stable forward identity and final upstream address. Callers must invoke
    /// this only after governance authorizes the action.
    pub async fn broker(
        &self,
        binding: &CredentialBinding,
        (forward_id, address): (&str, &str),
        purpose: CredentialPurpose,
        scope: &UseScope<'_>,
    ) -> Result<BrokeredCredential, BrokerError> {
        self.broker_with_admission(binding, (forward_id, address), purpose, (scope, None))
            .await
    }

    /// Resolve credentials. When admission is supplied, cache the result only
    /// while that forward registration is open.
    pub async fn broker_with_admission(
        &self,
        binding: &CredentialBinding,
        (forward_id, address): (&str, &str),
        purpose: CredentialPurpose,
        (scope, admission): (&UseScope<'_>, Option<&crate::registry::ForwardAdmission>),
    ) -> Result<BrokeredCredential, BrokerError> {
        let now = OffsetDateTime::now_utc();
        let origin = binding.origin.as_str().to_owned();
        let fail = |outcome, kind| Self::fail(binding, purpose, &origin, outcome, kind);

        // Fail-closed scope enforcement runs before any secret is resolved.
        binding
            .validate()
            .map_err(|e| fail(ResolutionOutcome::Failed, e.into()))?;
        binding
            .authorize_use(forward_id, address, purpose, scope)
            .map_err(|e| fail(ResolutionOutcome::Denied, e.into()))?;
        let target = UseTarget {
            forward_id,
            origin: &origin,
            purpose,
            scope,
        };
        self.resolve_all(binding, &target, (now, admission))
            .await
            .and_then(|resolution| resolution.finish(binding, forward_id, &origin, purpose))
            .map_err(|kind| fail(ResolutionOutcome::Failed, kind))
    }

    /// Resolve every secret reference of the binding, in order.
    async fn resolve_all(
        &self,
        binding: &CredentialBinding,
        target: &UseTarget<'_>,
        (now, admission): (OffsetDateTime, Option<&crate::registry::ForwardAdmission>),
    ) -> Result<Resolution, BrokerErrorKind> {
        let context = resolution_context(target);
        let mut resolution = Resolution::new(binding.secret_refs.len());
        for secret_ref in &binding.secret_refs {
            resolution
                .resolver_types
                .push(secret_ref.scheme().to_owned());
            let key = build_cache_key(binding, target, secret_ref);
            let resolved = self
                .resolve_one(binding, &key, &context, (now, admission))
                .await?;
            resolution.record(resolved);
        }
        Ok(resolution)
    }

    async fn resolve_one(
        &self,
        binding: &CredentialBinding,
        key: &CacheKey,
        context: &ResolutionContext,
        (now, admission): (OffsetDateTime, Option<&crate::registry::ForwardAdmission>),
    ) -> Result<Resolved, BrokerErrorKind> {
        if let Some((material, category)) = self.cache.get(key, now) {
            return Ok(Resolved {
                material,
                fresh: false,
                category,
            });
        }

        // Single-flight: serialize concurrent resolution for this exact key.
        let lock = self.inflight_lock(key);
        let guard = lock.lock().await;

        // Re-check the cache now that we hold the single-flight lock.
        if let Some((material, category)) = self.cache.get(key, now) {
            drop(guard);
            self.remove_inflight_lock(key, &lock);
            return Ok(Resolved {
                material,
                fresh: false,
                category,
            });
        }

        let resolution = self.resolvers.resolve(&key.secret_ref, context).await;
        let result = match resolution {
            Ok(resolved) => Ok(self.cache_resolved(binding, key, resolved, (now, admission))),
            Err(error) => Err(error.into()),
        };
        drop(guard);
        self.remove_inflight_lock(key, &lock);
        result
    }

    /// Caches a fresh resolution when the binding allows it.
    fn cache_resolved(
        &self,
        binding: &CredentialBinding,
        key: &CacheKey,
        resolved: ResolvedSecret,
        (now, admission): (OffsetDateTime, Option<&crate::registry::ForwardAdmission>),
    ) -> Resolved {
        let expiry = effective_expiry(resolved.expires_at(), binding.cache.max_ttl_seconds, now);
        let category = classify_expiry(resolved.expires_at(), binding.cache.max_ttl_seconds);
        let material = resolved.into_material();
        if let Some(expires_at) = expiry {
            let cache = || {
                self.cache
                    .insert(key.clone(), material.clone(), expires_at, category)
            };
            if let Some(admission) = admission {
                // Deletion closes admission before invalidating the cache.
                // A pending resolution must not refill it after deletion.
                let _ = admission.while_open(cache);
            } else {
                cache();
            }
        }
        Resolved {
            material,
            fresh: true,
            category,
        }
    }

    fn inflight_lock(&self, key: &CacheKey) -> Arc<tokio::sync::Mutex<()>> {
        let mut guard = match self.inflight.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard
            .entry(key.clone())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn remove_inflight_lock(&self, key: &CacheKey, lock: &Arc<tokio::sync::Mutex<()>>) {
        let mut guard = match self.inflight.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard
            .get(key)
            .is_some_and(|current| Arc::ptr_eq(current, lock) && Arc::strong_count(current) == 2)
        {
            guard.remove(key);
        }
    }

    fn fail(
        binding: &CredentialBinding,
        purpose: CredentialPurpose,
        origin: &str,
        outcome: ResolutionOutcome,
        kind: BrokerErrorKind,
    ) -> BrokerError {
        let audit = CredentialAuditRecord {
            binding_id: binding.id.clone(),
            binding_revision: binding.revision,
            resolver_types: binding
                .secret_refs
                .iter()
                .map(|r| r.scheme().to_owned())
                .collect(),
            outcome,
            mechanism: mechanism_name(binding),
            forward_id: binding.forward_id.clone(),
            upstream_origin: origin.to_owned(),
            purpose,
            expiry_category: ExpiryCategory::NotCached,
            failure_reason: Some(kind.reason_code()),
            actor: None,
        };
        BrokerError { kind, audit }
    }
}

impl std::fmt::Debug for CredentialBroker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialBroker")
            .field("resolvers", &self.resolvers)
            .field("cache", &self.cache)
            .finish()
    }
}

struct Resolved {
    material: SecretMaterial,
    fresh: bool,
    category: ExpiryCategory,
}

/// Secrets resolved so far for one brokerage request.
struct Resolution {
    materials: Vec<SecretMaterial>,
    resolver_types: Vec<String>,
    any_fresh: bool,
    expiry_category: ExpiryCategory,
}

impl Resolution {
    fn new(capacity: usize) -> Self {
        Self {
            materials: Vec::with_capacity(capacity),
            resolver_types: Vec::new(),
            any_fresh: false,
            expiry_category: ExpiryCategory::NotCached,
        }
    }

    fn record(&mut self, resolved: Resolved) {
        if resolved.fresh {
            self.any_fresh = true;
        }
        if resolved.category != ExpiryCategory::NotCached {
            self.expiry_category = resolved.category;
        }
        self.materials.push(resolved.material);
    }

    /// Builds the headers and the audit record from the resolved secrets.
    fn finish(
        self,
        binding: &CredentialBinding,
        forward_id: &str,
        origin: &str,
        purpose: CredentialPurpose,
    ) -> Result<BrokeredCredential, BrokerErrorKind> {
        let headers = binding.mechanism.build_headers(&self.materials)?;
        let outcome = if self.any_fresh {
            ResolutionOutcome::Resolved
        } else {
            ResolutionOutcome::CacheHit
        };
        Ok(BrokeredCredential {
            headers,
            redaction_material: self.materials,
            audit: CredentialAuditRecord {
                binding_id: binding.id.clone(),
                binding_revision: binding.revision,
                resolver_types: self.resolver_types,
                outcome,
                mechanism: mechanism_name(binding),
                forward_id: forward_id.to_owned(),
                upstream_origin: origin.to_owned(),
                purpose,
                expiry_category: self.expiry_category,
                failure_reason: None,
                actor: None,
            },
        })
    }
}

/// The resolver context of a brokerage request.
/// The authorized use that one brokerage call serves.
#[derive(Clone, Copy)]
struct UseTarget<'a> {
    forward_id: &'a str,
    origin: &'a str,
    purpose: CredentialPurpose,
    scope: &'a UseScope<'a>,
}

fn resolution_context(target: &UseTarget<'_>) -> ResolutionContext {
    let UseTarget {
        forward_id,
        origin,
        purpose,
        scope,
    } = *target;
    ResolutionContext {
        namespace: scope.namespace.map(str::to_owned),
        governed_item_type: None,
        governed_item_id: scope.governed_item.map(str::to_owned),
        forward_id: Some(forward_id.to_owned()),
        upstream_origin: Some(origin.to_owned()),
        operation: scope.operation.map(str::to_owned),
        identity: scope.identity.map(str::to_owned),
        correlation_id: None,
        purpose: Some(purpose),
    }
}

const fn classify_expiry(
    resolver_expiry: Option<OffsetDateTime>,
    max_ttl_seconds: Option<u64>,
) -> ExpiryCategory {
    match (resolver_expiry, max_ttl_seconds) {
        (Some(_), Some(_)) => ExpiryCategory::Earliest,
        (Some(_), None) => ExpiryCategory::ResolverProvided,
        (None, Some(_)) => ExpiryCategory::BindingTtl,
        (None, None) => ExpiryCategory::NotCached,
    }
}

fn mechanism_name(binding: &CredentialBinding) -> String {
    match binding.mechanism {
        wanaku_types::credentials::injection::InjectionMechanism::Bearer => "bearer",
        wanaku_types::credentials::injection::InjectionMechanism::NamedHeader { .. } => {
            "named_header"
        }
        wanaku_types::credentials::injection::InjectionMechanism::Basic => "basic",
    }
    .to_owned()
}

fn build_cache_key(
    binding: &CredentialBinding,
    target: &UseTarget<'_>,
    secret_ref: &SecretRef,
) -> CacheKey {
    let UseTarget {
        forward_id,
        origin,
        purpose,
        scope,
    } = *target;
    CacheKey {
        binding_id: binding.id.clone(),
        binding_revision: binding.revision,
        binding_generation: binding.cache_generation,
        resolver_scheme: secret_ref.scheme().to_owned(),
        secret_ref: secret_ref.clone(),
        purpose,
        forward_id: forward_id.to_owned(),
        origin: origin.to_owned(),
        // Resolvers receive this complete context. Every caller-supplied scope
        // dimension is therefore part of the cache boundary, even when the
        // binding does not restrict that dimension itself.
        namespace: scope.namespace.map(str::to_owned),
        identity: scope.identity.map(str::to_owned),
        governed_item: scope.governed_item.map(str::to_owned),
        operation: scope.operation.map(str::to_owned),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use wanaku_types::credentials::binding::NormalizedOrigin;
    use wanaku_types::credentials::fake_resolver::FakeResolver;
    use wanaku_types::credentials::injection::InjectionMechanism;

    fn registry() -> ResolverRegistry {
        ResolverRegistry::new()
            .with_resolver(Arc::new(FakeResolver::new().with_value("token", "s3cr3t")))
    }

    fn binding() -> CredentialBinding {
        CredentialBinding {
            id: "b1".to_owned(),
            forward_id: "fwd-a".to_owned(),
            origin: NormalizedOrigin::from_address("https://api.example.com").unwrap(),
            mechanism: InjectionMechanism::Bearer,
            secret_refs: vec![SecretRef::parse("fake:token").unwrap()],
            allowed_purposes: vec![CredentialPurpose::Invocation],
            restrictions: wanaku_types::credentials::binding::BindingRestrictions::default(),
            cache: wanaku_types::credentials::binding::CacheRules::default(),
            revision: 1,
            cache_generation: 0,
        }
    }

    #[tokio::test]
    async fn brokers_bearer_header() {
        let broker = CredentialBroker::new(registry());
        let out = broker
            .broker(
                &binding(),
                ("fwd-a", "https://api.example.com/mcp"),
                CredentialPurpose::Invocation,
                &UseScope::default(),
            )
            .await
            .unwrap();
        assert_eq!(out.headers[0].name(), "authorization");
        assert_eq!(
            out.headers[0].expose_value().expose_str(),
            Some("Bearer s3cr3t")
        );
        assert_eq!(out.audit.outcome, ResolutionOutcome::Resolved);
        assert_eq!(out.audit.failure_reason, None);
    }

    #[tokio::test]
    async fn does_not_cache_without_expiry_or_ttl() {
        let broker = CredentialBroker::new(registry());
        broker
            .broker(
                &binding(),
                ("fwd-a", "https://api.example.com"),
                CredentialPurpose::Invocation,
                &UseScope::default(),
            )
            .await
            .unwrap();
        assert!(broker.cache().is_empty());
    }

    #[tokio::test]
    async fn caches_with_binding_ttl() {
        let mut b = binding();
        b.cache.max_ttl_seconds = Some(60);
        let broker = CredentialBroker::new(registry());
        let first = broker
            .broker(
                &b,
                ("fwd-a", "https://api.example.com"),
                CredentialPurpose::Invocation,
                &UseScope::default(),
            )
            .await
            .unwrap();
        assert_eq!(first.audit.outcome, ResolutionOutcome::Resolved);
        assert_eq!(broker.cache().len(), 1);
        let second = broker
            .broker(
                &b,
                ("fwd-a", "https://api.example.com"),
                CredentialPurpose::Invocation,
                &UseScope::default(),
            )
            .await
            .unwrap();
        assert_eq!(second.audit.outcome, ResolutionOutcome::CacheHit);
        assert_eq!(second.audit.expiry_category, ExpiryCategory::BindingTtl);
        assert!(!format!("{:?}", second.audit).contains("fake:token"));
        assert!(broker.inflight.lock().is_ok_and(|locks| locks.is_empty()));
    }

    #[tokio::test]
    async fn recreated_binding_does_not_reuse_cache_at_the_same_revision()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::registry::{BindingWrite, RuntimeRegistry};

        let broker = CredentialBroker::new(registry());
        let registry = RuntimeRegistry::new();
        let mut definition = binding();
        definition.cache.max_ttl_seconds = Some(60);
        let original = registry.save_binding(definition.clone(), BindingWrite::Create)?;
        let resolve = async |binding: &CredentialBinding| {
            let credential = broker
                .broker(
                    binding,
                    ("fwd-a", "https://api.example.com"),
                    CredentialPurpose::Invocation,
                    &UseScope::default(),
                )
                .await?;
            Ok::<_, BrokerError>(credential.audit.outcome)
        };
        assert_eq!(resolve(&original).await?, ResolutionOutcome::Resolved);
        assert!(registry.delete_binding(&definition.id)?);
        let recreated = registry.save_binding(definition, BindingWrite::Create)?;
        assert_eq!(original.revision, recreated.revision);
        assert_eq!(resolve(&recreated).await?, ResolutionOutcome::Resolved);
        assert_eq!(resolve(&recreated).await?, ResolutionOutcome::CacheHit);
        Ok(())
    }

    #[tokio::test]
    async fn denies_before_resolution_on_origin_mismatch() {
        let broker = CredentialBroker::new(registry());
        let err = broker
            .broker(
                &binding(),
                ("fwd-a", "https://evil.example.com"),
                CredentialPurpose::Invocation,
                &UseScope::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(err.audit.outcome, ResolutionOutcome::Denied);
        assert_eq!(err.audit.failure_reason.as_deref(), Some("origin_mismatch"));
        assert!(broker.cache().is_empty());
    }

    #[tokio::test]
    async fn unknown_scheme_fails_closed() {
        let mut b = binding();
        b.secret_refs = vec![SecretRef::parse("vault:token").unwrap()];
        let broker = CredentialBroker::new(registry());
        let err = broker
            .broker(
                &b,
                ("fwd-a", "https://api.example.com"),
                CredentialPurpose::Invocation,
                &UseScope::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(
            err.audit.failure_reason.as_deref(),
            Some("unknown_resolver_scheme")
        );
    }

    #[test]
    fn cache_key_includes_unrestricted_resolver_context() {
        let binding = binding();
        let reference = SecretRef::parse("fake:token").unwrap();
        let key = |namespace| {
            let scope = UseScope {
                namespace: Some(namespace),
                ..UseScope::default()
            };
            let target = UseTarget {
                forward_id: "fwd-a",
                origin: binding.origin.as_str(),
                purpose: CredentialPurpose::Invocation,
                scope: &scope,
            };
            build_cache_key(&binding, &target, &reference)
        };
        let (prod, dev) = (key("prod"), key("dev"));
        assert_ne!(prod, dev);
    }

    /// Cache key of the `fake:token` reference with the default scope.
    fn token_key(purpose: CredentialPurpose, forward_id: &str, origin: &str) -> CacheKey {
        let reference = SecretRef::parse("fake:token").unwrap();
        let target = UseTarget {
            forward_id,
            origin,
            purpose,
            scope: &UseScope::default(),
        };
        build_cache_key(&binding(), &target, &reference)
    }

    #[test]
    fn cache_key_distinct_per_origin_forward_and_purpose() {
        let api = "https://api.example.com:443";
        let base = token_key(CredentialPurpose::Invocation, "fwd-a", api);

        // A different origin must never reuse the same cache entry.
        let other_origin = token_key(
            CredentialPurpose::Invocation,
            "fwd-a",
            "https://other.example.com:443",
        );
        assert_ne!(base, other_origin);

        // A different forward must never reuse the same cache entry.
        let other_forward = token_key(CredentialPurpose::Invocation, "fwd-b", api);
        assert_ne!(base, other_forward);

        // A different purpose must never reuse the same cache entry.
        let other_purpose = token_key(CredentialPurpose::Discovery, "fwd-a", api);
        assert_ne!(base, other_purpose);
    }
}
