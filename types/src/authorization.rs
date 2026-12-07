//! Request authorization supplied by a trusted external integration.

use std::collections::HashSet;
use std::sync::Arc;

use crate::registry::validate_namespace_name;

/// Principal and namespace grants established outside Wanaku.
///
/// Trusted integration code inserts this value into request extensions after
/// authentication and authorization. Use a stable, issuer-qualified principal.
/// Request headers, body fields, and route metadata are not authorization.
#[derive(Clone)]
pub struct ExternalAuthorization {
    principal: Arc<str>,
    namespaces: Arc<HashSet<String>>,
}

impl ExternalAuthorization {
    /// Construct the context from externally verified principal and grants.
    #[must_use]
    pub fn new(principal: &str, namespaces: impl IntoIterator<Item = String>) -> Option<Self> {
        if principal.trim().is_empty() {
            return None;
        }
        let namespaces: HashSet<_> = namespaces.into_iter().collect();
        for namespace in &namespaces {
            validate_namespace_name(namespace.strip_prefix("virtual-ns/").unwrap_or(namespace))
                .ok()?;
        }
        Some(Self {
            principal: Arc::from(principal),
            namespaces: Arc::new(namespaces),
        })
    }

    #[must_use]
    pub fn principal(&self) -> &str {
        &self.principal
    }

    #[must_use]
    pub fn permits(&self, namespace: &str) -> bool {
        self.namespaces.contains(namespace)
    }
}
