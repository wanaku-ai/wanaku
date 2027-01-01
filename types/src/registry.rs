#![cfg_attr(
    feature = "openapi",
    allow(
        clippy::large_stack_frames,
        reason = "utoipa::ToSchema derive generates large stack frames"
    )
)]

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::credentials::CredentialPurpose;

/// MCP definition fields retained independently of Wanaku routing metadata.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ToolDefinitionMetadata {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "outputSchema",
        alias = "output_schema"
    )]
    pub output_schema: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "_meta",
        alias = "meta"
    )]
    pub meta: Option<serde_json::Value>,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

impl ToolDefinitionMetadata {
    /// Retain MCP fields without accepting upstream routing or ownership fields.
    pub fn from_mcp_definition(definition: &serde_json::Value) -> Result<Self, serde_json::Error> {
        let mut fields: serde_json::Map<String, serde_json::Value> =
            serde_json::from_value(definition.clone())?;
        fields.retain(|key, _| !tool_internal_field(key));
        serde_json::from_value(serde_json::Value::Object(fields))
    }
}

fn tool_internal_field(key: &str) -> bool {
    matches!(
        key,
        "name"
            | "description"
            | "inputSchema"
            | "input_schema"
            | "uri"
            | "type"
            | "labels"
            | "id"
            | "namespace"
            | "forwardId"
            | "forward_id"
            | "enabled"
    )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ToolEntry {
    pub name: String,
    pub description: String,
    pub uri: String,
    #[serde(rename = "type")]
    #[cfg_attr(feature = "openapi", schema(rename = "type"))]
    pub type_: String,
    #[serde(rename = "inputSchema", alias = "input_schema")]
    pub input_schema: serde_json::Value,
    #[serde(flatten)]
    pub mcp: ToolDefinitionMetadata,
    #[serde(default)]
    pub labels: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    /// Stable identity of the forward that owns this discovered tool.
    ///
    /// The forward name is immutable and serves as the `forwardId`. Routing
    /// resolves the current upstream address from this identifier at invocation
    /// time. The upstream address is never used as forward identity.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "forwardId",
        alias = "forward_id"
    )]
    pub forward_id: Option<String>,
    /// Whether MCP clients can list and invoke this entry. The management API
    /// lists disabled entries; MCP calls do not. Forward-sourced entries are
    /// disabled instead of deleted, because the next discovery restores them.
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ResourceEntry {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub location: String,
    #[serde(rename = "type")]
    #[cfg_attr(feature = "openapi", schema(rename = "type"))]
    pub type_: String,
    #[serde(default, rename = "mimeType", alias = "mime_type")]
    pub mime_type: String,
    #[serde(default)]
    pub labels: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    /// Stable identity of the forward that owns this discovered resource.
    ///
    /// The forward name is immutable and serves as the `forwardId`. Routing
    /// resolves the current upstream address from this identifier at read time.
    /// The upstream address is never used as forward identity.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "forwardId",
        alias = "forward_id"
    )]
    pub forward_id: Option<String>,
    /// Whether MCP clients can list and invoke this entry. The management API
    /// lists disabled entries; MCP calls do not. Forward-sourced entries are
    /// disabled instead of deleted, because the next discovery restores them.
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PromptArgument {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub required: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "lowercase")]
pub enum PromptRole {
    User,
    Assistant,
    System,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PromptMessage {
    pub role: PromptRole,
    pub content: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PromptEntry {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub arguments: Vec<PromptArgument>,
    #[serde(default)]
    pub messages: Vec<PromptMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    /// Stable identity of the forward that owns this discovered prompt.
    ///
    /// The forward name is immutable and serves as the `forwardId`. Routing
    /// resolves the current upstream address from this identifier at retrieval
    /// time. The upstream address is never used as forward identity.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "forwardId",
        alias = "forward_id"
    )]
    pub forward_id: Option<String>,
    /// Whether MCP clients can list and invoke this entry. The management API
    /// lists disabled entries; MCP calls do not. Forward-sourced entries are
    /// disabled instead of deleted, because the next discovery restores them.
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct McpServerInfo {
    #[serde(rename = "serverName", alias = "server_name")]
    pub server_name: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "websiteUrl",
        alias = "website_url"
    )]
    pub website_url: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub extensions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ForwardEntry {
    pub name: String,
    pub address: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "serverInfo",
        alias = "server_info"
    )]
    pub server_info: Option<McpServerInfo>,
    #[serde(default)]
    pub labels: HashMap<String, String>,
    #[serde(default = "default_true")]
    pub available: bool,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "statusMessage",
        alias = "status_message"
    )]
    pub status_message: Option<String>,
    /// Credential bindings referenced by purpose (discovery / invocation).
    ///
    /// Only the opaque, non-secret binding identifier is stored here. The
    /// binding itself is a separate top-level resource owned by this forward.
    #[serde(
        default,
        skip_serializing_if = "HashMap::is_empty",
        rename = "credentialBindings",
        alias = "credential_bindings"
    )]
    pub credential_bindings: HashMap<CredentialPurpose, String>,
    /// `true` when the forward comes from `wanaku.yaml`. Wanaku registers a
    /// static forward again at each startup and does not persist it. The
    /// management API creates forwards with `false`; a replacement of a static
    /// forward stays static.
    #[serde(default, rename = "static")]
    #[cfg_attr(feature = "openapi", schema(read_only))]
    pub is_static: bool,
}

const fn default_true() -> bool {
    true
}

impl ForwardEntry {
    /// The stable, immutable forward identity used for routing and credential
    /// provenance. The forward name is immutable and serves as the `forwardId`.
    #[must_use]
    pub fn forward_id(&self) -> &str {
        &self.name
    }

    /// The binding identifier configured for the given credential purpose.
    #[must_use]
    pub fn binding_for(&self, purpose: crate::credentials::CredentialPurpose) -> Option<&str> {
        self.credential_bindings.get(&purpose).map(String::as_str)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct NamespaceEntry {
    /// Concrete namespaces exposed by this virtual namespace.
    /// A present, empty list defines an empty virtual namespace.
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "targets")]
    pub members: Option<Vec<String>>,
    #[serde(alias = "path")]
    pub name: String,
    #[serde(default)]
    pub labels: HashMap<String, String>,
    /// Deny MCP and A2A requests to this namespace without a verified identity.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "authRequired",
        alias = "auth_required"
    )]
    pub auth_required: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audience: Option<String>,
}

impl NamespaceEntry {
    pub const fn is_virtual(&self) -> bool {
        self.members.is_some()
    }
}

/// Validates that a namespace name follows DNS-label conventions:
/// lowercase alphanumeric and hyphens, 1-63 chars, must start and end
/// with an alphanumeric character. The name doubles as the URL path
/// segment and unique identifier.
pub fn validate_namespace_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("namespace name must not be empty".to_owned());
    }

    if name.len() > 63 {
        return Err(format!(
            "namespace name must be at most 63 characters, got {}",
            name.len()
        ));
    }

    if !name
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(
            "namespace name must contain only lowercase alphanumeric characters and hyphens"
                .to_owned(),
        );
    }

    if name.starts_with('-') || name.ends_with('-') {
        return Err("namespace name must not start or end with a hyphen".to_owned());
    }

    Ok(())
}

pub const MCP_FORWARD_TYPE: &str = "mcp-forward";

pub const IS_TEMPLATE_LABEL: &str = "wanaku.is_template";
pub const FORWARD_HEADERS_LABEL: &str = "wanaku.forward_headers";
pub const INJECT_HEADER_ARGS_LABEL: &str = "wanaku.inject_header_args";

impl ToolEntry {
    /// Return the complete MCP definition without internal routing fields.
    #[must_use]
    pub fn mcp_definition(&self) -> serde_json::Value {
        let mut definition: serde_json::Map<String, serde_json::Value> = self
            .mcp
            .extra
            .iter()
            .filter(|(key, _)| !tool_internal_field(key))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        for (key, value) in [
            ("outputSchema", self.mcp.output_schema.clone()),
            ("annotations", self.mcp.annotations.clone()),
            (
                "title",
                self.mcp.title.clone().map(serde_json::Value::String),
            ),
            ("_meta", self.mcp.meta.clone()),
        ] {
            if let Some(value) = value {
                definition.insert(key.to_owned(), value);
            }
        }
        definition.insert("name".to_owned(), serde_json::json!(self.name));
        definition.insert(
            "description".to_owned(),
            serde_json::json!(self.description),
        );
        definition.insert("inputSchema".to_owned(), self.input_schema.clone());
        serde_json::Value::Object(definition)
    }

    pub fn is_mcp_forward(&self) -> bool {
        self.type_ == MCP_FORWARD_TYPE
    }

    pub fn forward_headers(&self) -> Vec<String> {
        self.labels
            .get(FORWARD_HEADERS_LABEL)
            .map(|v| {
                v.split(',')
                    .map(|s| s.trim().to_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn inject_header_args(&self) -> bool {
        self.labels
            .get(INJECT_HEADER_ARGS_LABEL)
            .is_none_or(|v| v != "false")
    }
}

impl ResourceEntry {
    pub fn is_mcp_forward(&self) -> bool {
        self.type_ == MCP_FORWARD_TYPE
    }

    pub fn is_template(&self) -> bool {
        self.labels
            .get(IS_TEMPLATE_LABEL)
            .is_some_and(|v| v == "true")
    }
}

pub const DEFAULT_NAMESPACE: &str = "default";

/// Injects the request-ID tracking argument into a tool's input schema.
///
/// Exposed for [`RuntimeRegistry`](../../wanaku_infra/registry/struct.RuntimeRegistry.html)
/// (in `wanaku-infra`), which calls this when request-ID injection is enabled.
pub fn inject_request_id_arg(schema: &mut serde_json::Value) {
    let arg = crate::correlation::REQUEST_ID_ARG;

    if let Some(props) = schema.get_mut("properties").and_then(|p| p.as_object_mut()) {
        props.entry(arg).or_insert_with(|| {
            serde_json::json!({
                "type": "string",
                "description": "Conversation tracking ID provided in the system prompt"
            })
        });
    }

    if let Some(required) = schema.get_mut("required").and_then(|r| r.as_array_mut()) {
        if !required.iter().any(|v| v.as_str() == Some(arg)) {
            required.push(serde_json::Value::String(arg.to_owned()));
        }
    } else {
        if let Some(obj) = schema.as_object_mut() {
            obj.insert("required".to_owned(), serde_json::json!([arg]));
        }
    }
}

/// Stores tools by namespace and name. A name is unique in one namespace.
pub trait ToolRegistry: Send + Sync {
    fn list_tools(&self) -> Vec<ToolEntry>;
    /// List the enabled tools in a namespace. MCP filters use this method.
    fn list_tools_in_namespace(&self, namespace: &str) -> Vec<ToolEntry>;
    /// Get a tool by namespace and name, enabled or not. The management API
    /// uses this method.
    fn get_tool(&self, namespace: &str, name: &str) -> Option<ToolEntry>;
    /// Get an enabled tool in a namespace. MCP filters use this method.
    fn get_tool_in_namespace(&self, namespace: &str, name: &str) -> Option<ToolEntry>;
    fn register_tool(&self, tool: ToolEntry);
    fn register_tools_batch(&self, tools: Vec<ToolEntry>);
    /// Register each tool unless another owner already holds its namespace and
    /// name. Two entries have the same owner when their `forwardId` values are
    /// equal, including when both have no `forwardId`. Returns the skipped tools.
    fn register_tools_unless_taken(&self, tools: Vec<ToolEntry>) -> Vec<ToolEntry>;
    fn remove_tool(&self, namespace: &str, name: &str) -> bool;
    /// Set whether a tool is enabled. Returns `false` when the tool does not exist.
    fn set_tool_enabled(&self, namespace: &str, name: &str, enabled: bool) -> bool;
    /// Remove every tool that the forward with this `forwardId` owns, in all
    /// namespaces. Returns the number of removed tools.
    fn remove_tools_owned_by(&self, forward_id: &str) -> usize;
    fn tool_count(&self) -> usize;
}

/// Stores resources by namespace and name. A name is unique in one namespace.
pub trait ResourceRegistry: Send + Sync {
    fn list_resources(&self) -> Vec<ResourceEntry>;
    /// List the enabled resources in a namespace. MCP filters use this method.
    fn list_resources_in_namespace(&self, namespace: &str) -> Vec<ResourceEntry>;
    /// Get a resource by namespace and name, enabled or not. The management API
    /// uses this method.
    fn get_resource(&self, namespace: &str, name: &str) -> Option<ResourceEntry>;
    /// Get an enabled resource in a namespace. MCP filters use this method.
    fn get_resource_in_namespace(&self, namespace: &str, name: &str) -> Option<ResourceEntry>;
    fn register_resource(&self, resource: ResourceEntry);
    fn register_resources_batch(&self, resources: Vec<ResourceEntry>);
    /// Register each resource unless another owner already holds its namespace and
    /// name. Two entries have the same owner when their `forwardId` values are
    /// equal, including when both have no `forwardId`. Returns the skipped resources.
    fn register_resources_unless_taken(&self, resources: Vec<ResourceEntry>) -> Vec<ResourceEntry>;
    fn remove_resource(&self, namespace: &str, name: &str) -> bool;
    /// Set whether a resource is enabled. Returns `false` when the resource does not exist.
    fn set_resource_enabled(&self, namespace: &str, name: &str, enabled: bool) -> bool;
    /// Remove every resource that the forward with this `forwardId` owns, in all
    /// namespaces. Returns the number of removed resources.
    fn remove_resources_owned_by(&self, forward_id: &str) -> usize;
    fn resource_count(&self) -> usize;
}

/// Stores prompts by namespace and name. A name is unique in one namespace.
pub trait PromptRegistry: Send + Sync {
    fn list_prompts(&self) -> Vec<PromptEntry>;
    /// List the enabled prompts in a namespace. MCP filters use this method.
    fn list_prompts_in_namespace(&self, namespace: &str) -> Vec<PromptEntry>;
    /// Get a prompt by namespace and name, enabled or not. The management API
    /// uses this method.
    fn get_prompt(&self, namespace: &str, name: &str) -> Option<PromptEntry>;
    /// Get an enabled prompt in a namespace. MCP filters use this method.
    fn get_prompt_in_namespace(&self, namespace: &str, name: &str) -> Option<PromptEntry>;
    fn register_prompt(&self, prompt: PromptEntry);
    fn register_prompts_batch(&self, prompts: Vec<PromptEntry>);
    /// Register each prompt unless another owner already holds its namespace and
    /// name. Two entries have the same owner when their `forwardId` values are
    /// equal, including when both have no `forwardId`. Returns the skipped prompts.
    fn register_prompts_unless_taken(&self, prompts: Vec<PromptEntry>) -> Vec<PromptEntry>;
    fn remove_prompt(&self, namespace: &str, name: &str) -> bool;
    /// Set whether a prompt is enabled. Returns `false` when the prompt does not exist.
    fn set_prompt_enabled(&self, namespace: &str, name: &str, enabled: bool) -> bool;
    /// Remove every prompt that the forward with this `forwardId` owns, in all
    /// namespaces. Returns the number of removed prompts.
    fn remove_prompts_owned_by(&self, forward_id: &str) -> usize;
    fn prompt_count(&self) -> usize;
}

pub trait NamespaceRegistry: Send + Sync {
    fn list_namespaces(&self) -> Vec<NamespaceEntry>;
    fn get_namespace(&self, path: &str) -> Option<NamespaceEntry>;
    fn register_namespace(&self, namespace: NamespaceEntry);
    fn remove_namespace(&self, path: &str) -> bool;
}

pub trait ForwardRegistry: Send + Sync {
    fn list_forwards(&self) -> Vec<ForwardEntry>;
    fn get_forward(&self, name: &str) -> Option<ForwardEntry>;
    fn register_forward(&self, forward: ForwardEntry);
    fn remove_forward(&self, name: &str) -> bool;
}

/// Registry for credential bindings.
///
/// A [`CredentialBinding`](crate::credentials::CredentialBinding) is a top-level
/// resource owned by exactly one forward. Bindings hold only opaque secret
/// references; secret material is resolved just in time by the broker.
pub trait BindingRegistry: Send + Sync {
    /// List all credential bindings.
    fn list_bindings(&self) -> Vec<crate::credentials::CredentialBinding>;
    /// List the bindings owned by one forward.
    fn list_bindings_for_forward(
        &self,
        forward_id: &str,
    ) -> Vec<crate::credentials::CredentialBinding>;
    /// Get one binding by its stable identifier.
    fn get_binding(&self, id: &str) -> Option<crate::credentials::CredentialBinding>;
    /// Register or replace a binding. The revision is bumped when the stored
    /// content changes, so cached credentials for the old revision are never
    /// reused.
    fn register_binding(&self, binding: crate::credentials::CredentialBinding);
    /// Remove a binding by its identifier. Returns whether an entry was removed.
    fn remove_binding(&self, id: &str) -> bool;
    /// The number of registered bindings.
    fn binding_count(&self) -> usize;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complete_tool_definition_round_trips_without_routing_fields() -> Result<(), serde_json::Error>
    {
        let definition = serde_json::json!({
            "name": "test-tool", "description": "A test tool", "title": "Test",
            "inputSchema": {"type": "object"},
            "outputSchema": {"type": "object", "properties": {"answer": {"type": "integer"}}},
            "annotations": {"readOnlyHint": true, "idempotentHint": true},
            "_meta": {"example/version": 2},
            "icons": [{"src": "https://example.test/icon.png", "mimeType": "image/png"}],
            "x-extension": {"nested": [true, null, 42]}
        });
        let mut tool = sample_tool();
        tool.mcp = ToolDefinitionMetadata::from_mcp_definition(&definition)?;
        tool.namespace = Some("private".to_owned());
        tool.forward_id = Some("owner".to_owned());
        let restored: ToolEntry = serde_json::from_value(serde_json::to_value(&tool)?)?;
        assert_eq!(restored.mcp_definition(), definition);
        assert_eq!(restored.namespace.as_deref(), Some("private"));
        assert_eq!(restored.forward_id.as_deref(), Some("owner"));
        Ok(())
    }

    #[test]
    fn definition_extensions_cannot_override_authoritative_identity() {
        let mut tool = sample_tool();
        for key in [
            "name",
            "inputSchema",
            "namespace",
            "forwardId",
            "enabled",
            "uri",
        ] {
            tool.mcp
                .extra
                .insert(key.to_owned(), serde_json::json!("spoofed"));
        }
        let definition = tool.mcp_definition();
        assert_eq!(definition["name"], "test-tool");
        assert_eq!(definition["inputSchema"], tool.input_schema);
        for key in ["namespace", "forwardId", "enabled", "uri"] {
            assert!(definition.get(key).is_none());
        }
    }

    #[test]
    fn output_schema_accepts_configuration_and_api_spellings() -> Result<(), serde_json::Error> {
        let schema = serde_json::json!({"type": "object"});
        let configuration: ToolDefinitionMetadata = serde_json::from_value(serde_json::json!({
            "output_schema": schema, "meta": {"revision": 1}
        }))?;
        let api: ToolDefinitionMetadata = serde_json::from_value(serde_json::json!({
            "outputSchema": schema, "_meta": {"revision": 1}
        }))?;
        assert_eq!(configuration.output_schema, api.output_schema);
        assert_eq!(configuration.meta, api.meta);
        Ok(())
    }

    fn sample_tool() -> ToolEntry {
        ToolEntry {
            name: "test-tool".to_owned(),
            description: "A test tool".to_owned(),
            uri: "camel:http://example.com".to_owned(),
            type_: "http".to_owned(),
            mcp: Default::default(),
            input_schema: serde_json::json!({"type": "object"}),
            labels: HashMap::new(),
            id: None,
            namespace: None,
            forward_id: None,
            enabled: true,
        }
    }

    fn sample_resource() -> ResourceEntry {
        ResourceEntry {
            name: "test-resource".to_owned(),
            description: "A test resource".to_owned(),
            location: "/tmp/test.txt".to_owned(),
            type_: "file".to_owned(),
            mime_type: "text/plain".to_owned(),
            labels: HashMap::new(),
            id: None,
            namespace: None,
            forward_id: None,
            enabled: true,
        }
    }

    #[test]
    fn entries_default_to_enabled() {
        let tool: ToolEntry = serde_json::from_value(serde_json::json!({
            "name": "t", "description": "", "uri": "u", "type": "mcp-forward",
            "inputSchema": {"type": "object"}
        }))
        .expect("deserialize tool");
        assert!(tool.enabled);

        let resource: ResourceEntry = serde_json::from_value(serde_json::json!({
            "name": "r", "location": "l", "type": "mcp-forward"
        }))
        .expect("deserialize resource");
        assert!(resource.enabled);

        let prompt: PromptEntry =
            serde_json::from_value(serde_json::json!({"name": "p"})).expect("deserialize prompt");
        assert!(prompt.enabled);
    }

    #[test]
    fn resource_is_mcp_forward() {
        let mut resource = sample_resource();
        assert!(!resource.is_mcp_forward());

        resource.type_ = MCP_FORWARD_TYPE.to_owned();
        assert!(resource.is_mcp_forward());
    }

    #[test]
    fn tool_forward_headers_from_label() {
        let mut tool = sample_tool();
        assert!(tool.forward_headers().is_empty());

        tool.labels.insert(
            FORWARD_HEADERS_LABEL.to_owned(),
            "Authorization, DPoP".to_owned(),
        );
        let headers = tool.forward_headers();
        assert_eq!(headers.len(), 2);
        assert!(headers.contains(&"authorization".to_owned()));
        assert!(headers.contains(&"dpop".to_owned()));
    }

    #[test]
    fn tool_inject_header_args_default_true() {
        let tool = sample_tool();
        assert!(tool.inject_header_args());
    }

    #[test]
    fn tool_inject_header_args_explicit_false() {
        let mut tool = sample_tool();
        tool.labels
            .insert(INJECT_HEADER_ARGS_LABEL.to_owned(), "false".to_owned());
        assert!(!tool.inject_header_args());
    }

    #[test]
    fn tool_inject_header_args_explicit_true() {
        let mut tool = sample_tool();
        tool.labels
            .insert(INJECT_HEADER_ARGS_LABEL.to_owned(), "true".to_owned());
        assert!(tool.inject_header_args());
    }

    #[test]
    fn tool_forward_headers_empty_value() {
        let mut tool = sample_tool();
        tool.labels
            .insert(FORWARD_HEADERS_LABEL.to_owned(), String::new());
        assert!(tool.forward_headers().is_empty());
    }

    #[test]
    fn inject_request_id_adds_property_and_required() {
        let mut schema = serde_json::json!({
            "type": "object",
            "properties": {
                "message": {"type": "string"}
            }
        });
        super::inject_request_id_arg(&mut schema);

        let props = schema["properties"].as_object().map(|m| m.len());
        assert_eq!(props, Some(2));
        assert!(schema["properties"]["x-request-id"].is_object());
        assert_eq!(schema["required"], serde_json::json!(["x-request-id"]));
    }

    #[test]
    fn inject_request_id_appends_to_existing_required() {
        let mut schema = serde_json::json!({
            "type": "object",
            "properties": {
                "message": {"type": "string"}
            },
            "required": ["message"]
        });
        super::inject_request_id_arg(&mut schema);

        let required = schema["required"].as_array().map(|a| a.len());
        assert_eq!(required, Some(2));
    }

    #[test]
    fn inject_request_id_does_not_duplicate() {
        let mut schema = serde_json::json!({
            "type": "object",
            "properties": {
                "x-request-id": {"type": "string"}
            },
            "required": ["x-request-id"]
        });
        super::inject_request_id_arg(&mut schema);

        let props = schema["properties"].as_object().map(|m| m.len());
        assert_eq!(props, Some(1));
        let required = schema["required"].as_array().map(|a| a.len());
        assert_eq!(required, Some(1));
    }

    #[test]
    fn inject_request_id_handles_empty_object_schema() {
        let mut schema = serde_json::json!({"type": "object"});
        super::inject_request_id_arg(&mut schema);

        assert_eq!(schema["required"], serde_json::json!(["x-request-id"]));
    }

    #[test]
    fn mcp_server_info_serde_round_trip() {
        let info = McpServerInfo {
            server_name: "apache-camel".to_owned(),
            version: "4.22.0".to_owned(),
            description: Some("Apache Camel MCP server".to_owned()),
            website_url: Some("https://camel.apache.org".to_owned()),
            capabilities: vec!["tools".to_owned(), "resources".to_owned()],
            extensions: vec!["io.apache.camel/routes".to_owned()],
            instructions: Some("A Camel MCP server".to_owned()),
        };

        let json = serde_json::to_string(&info).expect("serialize");
        let parsed: McpServerInfo = serde_json::from_str(&json).expect("deserialize");

        assert_eq!(parsed.server_name, "apache-camel");
        assert_eq!(parsed.version, "4.22.0");
        assert_eq!(
            parsed.description.as_deref(),
            Some("Apache Camel MCP server")
        );
        assert_eq!(
            parsed.website_url.as_deref(),
            Some("https://camel.apache.org")
        );
        assert_eq!(parsed.capabilities.len(), 2);
        assert_eq!(parsed.extensions.len(), 1);
        assert_eq!(parsed.instructions.as_deref(), Some("A Camel MCP server"));
    }

    #[test]
    fn mcp_server_info_camel_case_keys() {
        let info = McpServerInfo {
            server_name: "test".to_owned(),
            version: "1.0".to_owned(),
            description: None,
            website_url: Some("https://example.com".to_owned()),
            capabilities: Vec::new(),
            extensions: Vec::new(),
            instructions: None,
        };

        let json = serde_json::to_string(&info).expect("serialize");
        assert!(json.contains("\"serverName\""), "expected camelCase key");
        assert!(
            !json.contains("\"server_name\""),
            "unexpected snake_case key"
        );
        assert!(
            json.contains("\"websiteUrl\""),
            "expected camelCase websiteUrl"
        );
        assert!(
            !json.contains("\"website_url\""),
            "unexpected snake_case website_url"
        );
    }

    #[test]
    fn forward_entry_with_server_info_round_trip() {
        let json = r#"{
            "name": "camel-prod",
            "address": "http://localhost:8180/mcp",
            "serverInfo": {
                "serverName": "apache-camel",
                "version": "4.22.0",
                "capabilities": ["tools"]
            },
            "labels": {"type": "camel"}
        }"#;

        let entry: ForwardEntry = serde_json::from_str(json).expect("deserialize");
        assert_eq!(entry.name, "camel-prod");
        assert!(entry.server_info.is_some());
        let si = entry.server_info.as_ref().unwrap();
        assert_eq!(si.server_name, "apache-camel");
        assert_eq!(entry.labels.get("type").map(|s| s.as_str()), Some("camel"));
    }

    #[test]
    fn forward_entry_without_server_info_backward_compat() {
        let json = r#"{"name": "legacy", "address": "http://x:1"}"#;
        let entry: ForwardEntry = serde_json::from_str(json).expect("deserialize");
        assert_eq!(entry.name, "legacy");
        assert!(entry.server_info.is_none());
        assert!(entry.labels.is_empty());
    }

    #[test]
    fn validate_namespace_name_valid() {
        assert!(validate_namespace_name("finance").is_ok());
        assert!(validate_namespace_name("my-ns").is_ok());
        assert!(validate_namespace_name("team-42").is_ok());
        assert!(validate_namespace_name("a").is_ok());
        assert!(validate_namespace_name("default").is_ok());
    }

    #[test]
    fn validate_namespace_name_empty() {
        assert!(validate_namespace_name("").is_err());
    }

    #[test]
    fn validate_namespace_name_too_long() {
        let long = "a".repeat(64);
        assert!(validate_namespace_name(&long).is_err());
        let max = "a".repeat(63);
        assert!(validate_namespace_name(&max).is_ok());
    }

    #[test]
    fn validate_namespace_name_invalid_chars() {
        assert!(validate_namespace_name("Finance").is_err());
        assert!(validate_namespace_name("my ns").is_err());
        assert!(validate_namespace_name("my_ns").is_err());
        assert!(validate_namespace_name("a.b").is_err());
        assert!(validate_namespace_name("ns!").is_err());
    }

    #[test]
    fn validate_namespace_name_leading_trailing_hyphen() {
        assert!(validate_namespace_name("-start").is_err());
        assert!(validate_namespace_name("end-").is_err());
        assert!(validate_namespace_name("-both-").is_err());
    }

    #[test]
    fn namespace_backward_compat_path_alias() {
        let json = r#"{"path": "finance"}"#;
        let ns: NamespaceEntry =
            serde_json::from_str(json).expect("should deserialize with path alias");
        assert_eq!(ns.name, "finance");
    }

    #[test]
    fn namespace_name_field() {
        let json = r#"{"name": "finance"}"#;
        let ns: NamespaceEntry = serde_json::from_str(json).expect("deserialize");
        assert_eq!(ns.name, "finance");
    }
}
