#![expect(
    dead_code,
    reason = "utoipa OpenAPI stubs — empty function bodies used only for path annotations"
)]

use utoipa::OpenApi;
use wanaku_feature_simulation::api::{
    CandidateSelection, Diagnostic, PolicyIdentity, ReplayDetail, ReplayJob, ReplayRequest,
    SimulationError, SimulationReport, SimulationRequest, StageDecision, SyntheticAction,
    ValidationReport, ValidationRequest,
};
use wanaku_feature_tool_handler::config::{HandlerDefinition, HandlerLimits};

use wanaku_feature_action_policy::api::{
    ActionPolicyRevisionResponse, ActivateRevisionRequest as ActivatePolicyRevisionRequest,
    UpdateActionPolicyRequest,
};
use wanaku_feature_action_policy::{
    ActionPolicy, Effect, MatchExpression, MatchKind, Predicate, Rule, Selectors, TargetType,
};
use wanaku_feature_evaluator::api::{
    ActivateRevisionRequest as ActivateEvaluatorRevisionRequest, EvaluatorReadiness,
    EvaluatorRevisionResponse, EvaluatorStatus, PatronusDownloads, PatronusInstallResponse,
    UpdateEvaluatorsRequest,
};
use wanaku_feature_evaluator::config::{
    EvaluatorDef, LlmDef, LlmOperation, NoulCriteria, NoulDef, OpaDef, PatronusDef, PatronusModel,
    ProcessorRef, SystemOneDef, SystemOneState, TriggerDef,
};
use wanaku_feature_plugins::api::{
    ConfigurePluginRequest, InstallPluginRequest, InstallPluginResponse, PluginCatalogEntry,
    PluginServiceTarget,
};
use wanaku_feature_plugins::manifest::{PluginManifest, PluginRequires, ServiceRequirement};
use wanaku_types::revision::{ActivationStatus, RevisionMetadata, RevisionOrigin};

use wanaku_infra::metrics::{
    AuditSnapshot, DecisionSnapshot, DurationSnapshot, EngineSnapshot, EvaluatorSnapshot,
    FilterSnapshot, GaugeSnapshot, GovernanceMetric, GovernanceOutcome, LlmSnapshot,
    MetricsSnapshot, PipelineSnapshot, SchemaSnapshot, WasmSnapshot,
};
use wanaku_types::audit::{AuditCategory, AuditDecision, AuditEvent, AuditHealth, AuditPage};
use wanaku_types::credentials::{
    BindingRestrictions, CacheRules, CredentialBinding, CredentialPurpose, InjectionMechanism,
    NormalizedOrigin, SecretRef,
};
use wanaku_types::registry::{
    ForwardEntry, McpServerInfo, NamespaceEntry, PromptArgument, PromptEntry, PromptMessage,
    ResourceEntry, ToolEntry,
};
use wanaku_types::semantic_audit::{
    AuditSource, SemanticAuditAcceptance, SemanticAuditEnvelope, SemanticRecord, SemanticResult,
    SemanticSource,
};

#[derive(serde::Serialize, utoipa::ToSchema)]
struct WanakuResponse<T: utoipa::ToSchema> {
    data: Option<T>,
    error: Option<String>,
}

#[derive(serde::Serialize, utoipa::ToSchema)]
struct ManagementErrorResponse {
    data: Option<serde_json::Value>,
    error: String,
}

use wanaku_types::trace::{ConversationPage, Timeline};

#[utoipa::path(get, path = "/api/v1/conversations", tag = "Conversation traces",
    params(("offset" = Option<usize>, Query), ("limit" = Option<usize>, Query),
           ("conversation_prefix" = Option<String>, Query), ("since_unix_us" = Option<u64>, Query)),
    responses((status = 200, description = "Retained conversations", body = WanakuResponse<ConversationPage>),
              (status = 400, description = "Invalid query", body = ManagementErrorResponse))
)]
const fn list_conversations() {}

#[utoipa::path(get, path = "/api/v1/conversations/{id}", tag = "Conversation traces",
    params(("id" = String, Path), ("offset" = Option<usize>, Query), ("limit" = Option<usize>, Query)),
    responses((status = 200, description = "Conversation timeline", body = WanakuResponse<Timeline>),
              (status = 400, description = "Invalid query", body = ManagementErrorResponse),
              (status = 404, description = "No retained spans", body = ManagementErrorResponse))
)]
const fn get_conversation_timeline() {}

#[utoipa::path(get, path = "/api/v1/traces/{id}", tag = "Conversation traces",
    params(("id" = String, Path), ("offset" = Option<usize>, Query), ("limit" = Option<usize>, Query)),
    responses((status = 200, description = "Trace timeline", body = WanakuResponse<Timeline>),
              (status = 400, description = "Invalid query", body = ManagementErrorResponse),
              (status = 404, description = "No retained spans", body = ManagementErrorResponse))
)]
const fn get_trace_timeline() {}

#[utoipa::path(delete, path = "/api/v1/traces", tag = "Conversation traces",
    responses(
        (status = 503, description = "Management writer or storage unavailable", body = ManagementErrorResponse),
        (status = 200, description = "Trace store cleared", body = WanakuResponse<bool>))
)]
const fn clear_traces() {}

// -- Health -------------------------------------------------------------------

#[utoipa::path(get, path = "/healthz", tag = "Health",
    responses((status = 200, description = "Server is healthy", body = serde_json::Value))
)]
const fn healthz() {}

#[utoipa::path(get, path = "/api/v1/tool-handlers", tag = "Tool handlers",
    responses((status = 200, description = "Registered WASM tool handlers", body = WanakuResponse<Vec<HandlerDefinition>>),
        (status = 503, description = "Handler runtime unavailable", body = ManagementErrorResponse))
)]
const fn list_tool_handlers() {}

#[utoipa::path(put, path = "/api/v1/tool-handlers", tag = "Tool handlers",
    request_body = Vec<HandlerDefinition>,
    description = "Validate and compile all components before atomically replacing the handler configuration. An empty array removes all handlers.",
    responses(
        (status = 503, description = "Management writer or storage unavailable", body = ManagementErrorResponse),
        (status = 200, description = "Handler configuration activated", body = WanakuResponse<serde_json::Value>),
        (status = 400, description = "Invalid configuration or component; active configuration retained", body = ManagementErrorResponse),
        (status = 500, description = "Handler activation task failed", body = ManagementErrorResponse))
)]
const fn replace_tool_handlers() {}

#[utoipa::path(get, path = "/api/v1/tool-handlers/{namespace}/{name}", tag = "Tool handlers",
    params(("namespace" = String, Path), ("name" = String, Path)),
    responses((status = 200, description = "Handler definition", body = WanakuResponse<HandlerDefinition>),
        (status = 404, description = "Handler not found", body = ManagementErrorResponse),
        (status = 503, description = "Handler runtime unavailable", body = ManagementErrorResponse))
)]
const fn get_tool_handler() {}

#[utoipa::path(delete, path = "/api/v1/tool-handlers/{namespace}/{name}", tag = "Tool handlers",
    params(("namespace" = String, Path), ("name" = String, Path)),
    responses(
        (status = 503, description = "Management writer or storage unavailable", body = ManagementErrorResponse),
        (status = 200, description = "Handler removed", body = WanakuResponse<serde_json::Value>),
        (status = 409, description = "Handler removal failed", body = ManagementErrorResponse),
        (status = 404, description = "Handler not found", body = ManagementErrorResponse))
)]
const fn delete_tool_handler() {}

use wanaku_types::agents::{AgentEntry, AgentView};

#[utoipa::path(get, path = "/api/v1/agents", tag = "Agents",
    params(("namespace" = Option<String>, Query)),
    responses((status = 200, description = "Agent operation completed", body = WanakuResponse<Vec<AgentView>>),
        (status = 400, description = "Invalid agent", body = ManagementErrorResponse),
        (status = 404, description = "Agent not found", body = ManagementErrorResponse),
        (status = 409, description = "Agent already exists", body = ManagementErrorResponse))
)]
const fn list_agents() {}

#[utoipa::path(get, path = "/api/v1/agents/{namespace}/{name}", tag = "Agents",
    params(("namespace" = String, Path), ("name" = String, Path)),
    responses((status = 200, description = "Agent operation completed", body = WanakuResponse<AgentView>),
        (status = 400, description = "Invalid agent", body = ManagementErrorResponse),
        (status = 404, description = "Agent not found", body = ManagementErrorResponse),
        (status = 409, description = "Agent already exists", body = ManagementErrorResponse))
)]
const fn get_agent() {}

#[utoipa::path(post, path = "/api/v1/agents", tag = "Agents",
    request_body = AgentEntry,
    responses(
        (status = 503, description = "Management writer or storage unavailable", body = ManagementErrorResponse),
        (status = 200, description = "Agent operation completed", body = WanakuResponse<AgentView>),
        (status = 400, description = "Invalid agent", body = ManagementErrorResponse),
        (status = 404, description = "Agent not found", body = ManagementErrorResponse),
        (status = 409, description = "Agent already exists", body = ManagementErrorResponse))
)]
const fn create_agent() {}

#[utoipa::path(put, path = "/api/v1/agents/{namespace}/{name}", tag = "Agents",
    params(("namespace" = String, Path), ("name" = String, Path)),
    request_body = AgentEntry,
    responses(
        (status = 503, description = "Management writer or storage unavailable", body = ManagementErrorResponse),
        (status = 200, description = "Agent operation completed", body = WanakuResponse<AgentView>),
        (status = 400, description = "Invalid agent", body = ManagementErrorResponse),
        (status = 404, description = "Agent not found", body = ManagementErrorResponse),
        (status = 409, description = "Agent already exists", body = ManagementErrorResponse))
)]
const fn update_agent() {}

#[utoipa::path(delete, path = "/api/v1/agents/{namespace}/{name}", tag = "Agents",
    description = "Removes an agent and its proxy route. Add `label.<key>=<value>` query \
        parameters to delete only when the agent has all the given labels. Without `label.*` \
        parameters, the delete is unconditional.",
    params(("namespace" = String, Path), ("name" = String, Path)),
    responses(
        (status = 503, description = "Management writer or storage unavailable", body = ManagementErrorResponse),
        (status = 200, description = "Agent operation completed", body = WanakuResponse<serde_json::Value>),
        (status = 400, description = "Invalid agent", body = ManagementErrorResponse),
        (status = 404, description = "Agent not found", body = ManagementErrorResponse),
        (status = 409, description = "A `label.<key>` precondition failed. The agent is kept", body = ManagementErrorResponse))
)]
const fn delete_agent() {}

// -- Tools --------------------------------------------------------------------

#[utoipa::path(get, path = "/api/v1/tools", tag = "Tools",
    responses((status = 200, description = "List all tools. For forwarded tools, uri is the Wanaku MCP endpoint for the tool namespace.", body = Vec<ToolEntry>))
)]
const fn list_tools() {}

#[utoipa::path(get, path = "/api/v1/tools/{name}", tag = "Tools",
    params(("name" = String, Path, description = "Tool name"),
        ("namespace" = Option<String>, Query, description = "Namespace of the tool. Default: `default`")),
    responses(
        (status = 200, description = "Tool found", body = ToolEntry),
        (status = 404, description = "Tool not found"),
    )
)]
const fn get_tool() {}

#[utoipa::path(delete, path = "/api/v1/tools/{name}", tag = "Tools",
    params(("name" = String, Path, description = "Tool name"),
        ("namespace" = Option<String>, Query, description = "Namespace of the tool. Default: `default`")),
    responses(
        (status = 503, description = "Management writer or storage unavailable", body = ManagementErrorResponse),
        (status = 200, description = "Tool removed"),
        (status = 404, description = "Tool not found"),
        (status = 409, description = "WASM tools must use the tool-handler lifecycle API", body = ManagementErrorResponse),
    )
)]
const fn delete_tool() {}

#[utoipa::path(put, path = "/api/v1/tools/{name}/enable", tag = "Tools",
    params(("name" = String, Path, description = "Tool name"),
        ("namespace" = Option<String>, Query, description = "Namespace of the tool. Default: `default`")),
    responses(
        (status = 503, description = "Management writer or storage unavailable", body = ManagementErrorResponse),
        (status = 200, description = "Tool enabled. MCP clients can list and use it.", body = ToolEntry),
        (status = 404, description = "Tool not found"),
        (status = 409, description = "WASM tools must use the tool-handler lifecycle API", body = ManagementErrorResponse),
    )
)]
const fn enable_tool() {}

#[utoipa::path(put, path = "/api/v1/tools/{name}/disable", tag = "Tools",
    params(("name" = String, Path, description = "Tool name"),
        ("namespace" = Option<String>, Query, description = "Namespace of the tool. Default: `default`")),
    responses(
        (status = 503, description = "Management writer or storage unavailable", body = ManagementErrorResponse),
        (status = 200, description = "Tool disabled. MCP clients cannot list or use it.", body = ToolEntry),
        (status = 404, description = "Tool not found"),
        (status = 409, description = "WASM tools must use the tool-handler lifecycle API", body = ManagementErrorResponse),
    )
)]
const fn disable_tool() {}

// -- Resources ----------------------------------------------------------------

#[utoipa::path(get, path = "/api/v1/resources", tag = "Resources",
    responses((status = 200, description = "List all resources", body = Vec<ResourceEntry>))
)]
const fn list_resources() {}

#[utoipa::path(get, path = "/api/v1/resources/{name}", tag = "Resources",
    params(("name" = String, Path, description = "Resource name"),
        ("namespace" = Option<String>, Query, description = "Namespace of the resource. Default: `default`")),
    responses(
        (status = 200, description = "Resource found", body = ResourceEntry),
        (status = 404, description = "Resource not found"),
    )
)]
const fn get_resource() {}

#[utoipa::path(delete, path = "/api/v1/resources/{name}", tag = "Resources",
    params(("name" = String, Path, description = "Resource name"),
        ("namespace" = Option<String>, Query, description = "Namespace of the resource. Default: `default`")),
    responses(
        (status = 409, description = "Registry changed during the request", body = ManagementErrorResponse),
        (status = 503, description = "Management writer or storage unavailable", body = ManagementErrorResponse),
        (status = 200, description = "Resource removed"),
        (status = 404, description = "Resource not found"),
    )
)]
const fn delete_resource() {}

#[utoipa::path(put, path = "/api/v1/resources/{name}/enable", tag = "Resources",
    params(("name" = String, Path, description = "Resource name"),
        ("namespace" = Option<String>, Query, description = "Namespace of the resource. Default: `default`")),
    responses(
        (status = 409, description = "Registry changed during the request", body = ManagementErrorResponse),
        (status = 503, description = "Management writer or storage unavailable", body = ManagementErrorResponse),
        (status = 200, description = "Resource enabled. MCP clients can list and use it.", body = ResourceEntry),
        (status = 404, description = "Resource not found"),
    )
)]
const fn enable_resource() {}

#[utoipa::path(put, path = "/api/v1/resources/{name}/disable", tag = "Resources",
    params(("name" = String, Path, description = "Resource name"),
        ("namespace" = Option<String>, Query, description = "Namespace of the resource. Default: `default`")),
    responses(
        (status = 409, description = "Registry changed during the request", body = ManagementErrorResponse),
        (status = 503, description = "Management writer or storage unavailable", body = ManagementErrorResponse),
        (status = 200, description = "Resource disabled. MCP clients cannot list or use it.", body = ResourceEntry),
        (status = 404, description = "Resource not found"),
    )
)]
const fn disable_resource() {}

// -- Prompts ------------------------------------------------------------------

#[utoipa::path(get, path = "/api/v1/prompts", tag = "Prompts",
    responses((status = 200, description = "List all prompts", body = Vec<PromptEntry>))
)]
const fn list_prompts() {}

#[utoipa::path(get, path = "/api/v1/prompts/{name}", tag = "Prompts",
    params(("name" = String, Path, description = "Prompt name"),
        ("namespace" = Option<String>, Query, description = "Namespace of the prompt. Default: `default`")),
    responses(
        (status = 200, description = "Prompt found", body = PromptEntry),
        (status = 404, description = "Prompt not found"),
    )
)]
const fn get_prompt() {}

#[utoipa::path(delete, path = "/api/v1/prompts/{name}", tag = "Prompts",
    params(("name" = String, Path, description = "Prompt name"),
        ("namespace" = Option<String>, Query, description = "Namespace of the prompt. Default: `default`")),
    responses(
        (status = 409, description = "Registry changed during the request", body = ManagementErrorResponse),
        (status = 503, description = "Management writer or storage unavailable", body = ManagementErrorResponse),
        (status = 200, description = "Prompt removed"),
        (status = 404, description = "Prompt not found"),
    )
)]
const fn delete_prompt() {}

#[utoipa::path(put, path = "/api/v1/prompts/{name}/enable", tag = "Prompts",
    params(("name" = String, Path, description = "Prompt name"),
        ("namespace" = Option<String>, Query, description = "Namespace of the prompt. Default: `default`")),
    responses(
        (status = 409, description = "Registry changed during the request", body = ManagementErrorResponse),
        (status = 503, description = "Management writer or storage unavailable", body = ManagementErrorResponse),
        (status = 200, description = "Prompt enabled. MCP clients can list and use it.", body = PromptEntry),
        (status = 404, description = "Prompt not found"),
    )
)]
const fn enable_prompt() {}

#[utoipa::path(put, path = "/api/v1/prompts/{name}/disable", tag = "Prompts",
    params(("name" = String, Path, description = "Prompt name"),
        ("namespace" = Option<String>, Query, description = "Namespace of the prompt. Default: `default`")),
    responses(
        (status = 409, description = "Registry changed during the request", body = ManagementErrorResponse),
        (status = 503, description = "Management writer or storage unavailable", body = ManagementErrorResponse),
        (status = 200, description = "Prompt disabled. MCP clients cannot list or use it.", body = PromptEntry),
        (status = 404, description = "Prompt not found"),
    )
)]
const fn disable_prompt() {}

// -- Namespaces ---------------------------------------------------------------

#[utoipa::path(get, path = "/api/v1/namespaces", tag = "Namespaces",
    responses((status = 200, description = "List all namespaces", body = Vec<NamespaceEntry>))
)]
const fn list_namespaces() {}

#[utoipa::path(get, path = "/api/v1/namespaces/{name}", tag = "Namespaces",
    params(("name" = String, Path, description = "Namespace name")),
    responses(
        (status = 200, description = "Namespace found", body = NamespaceEntry),
        (status = 404, description = "Namespace not found"),
    )
)]
const fn get_namespace() {}

#[utoipa::path(post, path = "/api/v1/namespaces", tag = "Namespaces",
    request_body = NamespaceEntry,
    responses(
        (status = 503, description = "Management writer or storage unavailable", body = ManagementErrorResponse),
        (status = 200, description = "Namespace registered", body = NamespaceEntry),
        (status = 400, description = "Invalid namespace name or virtual membership"),
        (status = 409, description = "Namespace already exists. Use PUT to update it", body = ManagementErrorResponse),
    )
)]
const fn create_namespace() {}

/// Updates the namespace metadata. The path name replaces the body name.
#[utoipa::path(put, path = "/api/v1/namespaces/{name}", tag = "Namespaces",
    params(("name" = String, Path, description = "Namespace name")),
    request_body = NamespaceEntry,
    responses(
        (status = 409, description = "Registry changed during the request", body = ManagementErrorResponse),
        (status = 503, description = "Management writer or storage unavailable", body = ManagementErrorResponse),
        (status = 200, description = "Namespace updated", body = WanakuResponse<NamespaceEntry>),
        (status = 400, description = "Invalid namespace name or virtual membership, malformed JSON, or missing body", body = ManagementErrorResponse),
    )
)]
const fn update_namespace() {}

#[utoipa::path(delete, path = "/api/v1/namespaces/{name}", tag = "Namespaces",
    params(("name" = String, Path, description = "Namespace name")),
    responses(
        (status = 503, description = "Management writer or storage unavailable", body = ManagementErrorResponse),
        (status = 200, description = "Namespace removed"),
        (status = 404, description = "Namespace not found"),
        (status = 409, description = "Namespace is referenced by a virtual namespace or contains A2A agents", body = ManagementErrorResponse),
    )
)]
const fn delete_namespace() {}

// -- Bindings -----------------------------------------------------------------

#[utoipa::path(get, path = "/api/v1/bindings", tag = "Bindings",
    responses((status = 200, description = "List all credential bindings (non-secret metadata only)", body = Vec<CredentialBinding>))
)]
const fn list_bindings() {}

#[utoipa::path(get, path = "/api/v1/bindings/{id}", tag = "Bindings",
    params(("id" = String, Path, description = "Credential binding ID, percent-encoded as one path component")),
    responses(
        (status = 200, description = "Binding found (non-secret metadata only)", body = CredentialBinding),
        (status = 404, description = "Binding not found"),
    )
)]
const fn get_binding() {}

#[utoipa::path(post, path = "/api/v1/bindings", tag = "Bindings",
    description = "Creates a binding definition. The server assigns its revision. Supply opaque secret references.",
    request_body = CredentialBinding,
    responses(
        (status = 201, description = "Credential binding created", body = WanakuResponse<CredentialBinding>),
        (status = 400, description = "Invalid credential binding definition", body = ManagementErrorResponse),
        (status = 409, description = "Binding ID already exists", body = ManagementErrorResponse),
        (status = 413, description = "Request body too large", body = ManagementErrorResponse),
        (status = 503, description = "Binding mutation unavailable", body = ManagementErrorResponse),
    )
)]
const fn create_binding() {}

#[utoipa::path(put, path = "/api/v1/bindings/{id}", tag = "Bindings",
    description = "Replaces an existing binding definition. The body ID must match the path ID. The owning forward stays fixed.",
    params(("id" = String, Path, description = "Credential binding ID, percent-encoded as one path component")),
    request_body = CredentialBinding,
    responses(
        (status = 200, description = "Credential binding updated", body = WanakuResponse<CredentialBinding>),
        (status = 400, description = "Invalid credential binding definition or mismatched ID", body = ManagementErrorResponse),
        (status = 404, description = "Binding not found", body = ManagementErrorResponse),
        (status = 409, description = "Owner changed or revision is exhausted", body = ManagementErrorResponse),
        (status = 413, description = "Request body too large", body = ManagementErrorResponse),
        (status = 503, description = "Binding mutation unavailable", body = ManagementErrorResponse),
    )
)]
const fn update_binding() {}

#[utoipa::path(delete, path = "/api/v1/bindings/{id}", tag = "Bindings",
    description = "Deletes a binding definition. Forward references stay in place and fail closed when used.",
    params(("id" = String, Path, description = "Credential binding ID, percent-encoded as one path component")),
    responses(
        (status = 409, description = "Registry changed during the request", body = ManagementErrorResponse),
        (status = 200, description = "Credential binding removed", body = WanakuResponse<serde_json::Value>),
        (status = 404, description = "Binding not found", body = ManagementErrorResponse),
        (status = 503, description = "Binding mutation unavailable", body = ManagementErrorResponse),
    )
)]
const fn delete_binding() {}

// -- Forwards -----------------------------------------------------------------

#[utoipa::path(get, path = "/api/v1/forwards", tag = "Forwards",
    responses((status = 200, description = "List all forwards", body = Vec<ForwardEntry>))
)]
const fn list_forwards() {}

#[utoipa::path(get, path = "/api/v1/forwards/{name}", tag = "Forwards",
    params(("name" = String, Path, description = "Forward name")),
    responses(
        (status = 200, description = "Forward found", body = ForwardEntry),
        (status = 404, description = "Forward not found"),
    )
)]
const fn get_forward() {}

#[utoipa::path(post, path = "/api/v1/forwards", tag = "Forwards",
    params(("replace" = Option<bool>, Query, description = "Set to `true` to replace an existing forward with the same name. Without it, an existing name returns 409")),
    request_body = ForwardEntry,
    responses(
        (status = 503, description = "Management writer or storage unavailable", body = ManagementErrorResponse),
        (status = 200, description = "Forward created and tools discovered", body = serde_json::Value),
        (status = 400, description = "Invalid forward JSON, namespace name or address", body = ManagementErrorResponse),
        (status = 409, description = "Forward already exists without replace=true, or the forward changed during discovery", body = ManagementErrorResponse),
        (status = 502, description = "Discovery of a replacement (`replace=true`) failed. The previous forward is kept", body = ManagementErrorResponse),
    )
)]
const fn create_forward() {}

#[utoipa::path(delete, path = "/api/v1/forwards/{name}", tag = "Forwards",
    description = "Removes a forward and the tools, resources and prompts discovered from it. \
        A successful delete prevents pending tool calls from submitting an upstream HTTP POST. \
        Tool calls whose HTTP POST was already submitted can complete independently. \
        Add `label.<key>=<value>` query parameters to delete only when the forward has all \
        the given labels. Without `label.*` parameters, the delete is unconditional.",
    params(("name" = String, Path, description = "Forward name")),
    responses(
        (status = 503, description = "Management writer or storage unavailable", body = ManagementErrorResponse),
        (status = 200, description = "Forward removed"),
        (status = 404, description = "Forward not found"),
        (status = 409, description = "A `label.<key>` precondition failed. The forward is kept", body = ManagementErrorResponse),
    )
)]
const fn delete_forward() {}

#[utoipa::path(post, path = "/api/v1/forwards/{name}/refreshes", tag = "Forwards",
    params(("name" = String, Path, description = "Forward name")),
    responses(
        (status = 503, description = "Management writer or storage unavailable", body = ManagementErrorResponse),
        (status = 200, description = "Forward refreshed", body = serde_json::Value),
        (status = 404, description = "Forward not found"),
        (status = 409, description = "Forward changed during discovery", body = ManagementErrorResponse),
    )
)]
const fn refresh_forward() {}

// -- Metrics ------------------------------------------------------------------

#[utoipa::path(get, path = "/api/v1/metrics", tag = "Metrics",
    responses((status = 200, description = "Metrics snapshot", body = MetricsSnapshot))
)]
const fn get_metrics() {}

// -- Audit --------------------------------------------------------------------
#[utoipa::path(post, path = "/api/v1/audit/semantic", tag = "Audit",
    request_body = SemanticAuditEnvelope,
    responses(
        (status = 200, description = "Accepted in memory; best effort persistence", body = WanakuResponse<SemanticAuditAcceptance>),
        (status = 400, description = "Invalid semantic audit envelope", body = ManagementErrorResponse),
        (status = 404, description = "Ingestion disabled", body = ManagementErrorResponse),
        (status = 409, description = "Source event ID conflict", body = ManagementErrorResponse),
        (status = 413, description = "Body exceeds 64 KiB", body = ManagementErrorResponse),
        (status = 429, description = "External capacity unavailable", body = ManagementErrorResponse),
        (status = 503, description = "Audit storage unavailable", body = ManagementErrorResponse)
    )
)]
const fn ingest_semantic_audit() {}

#[utoipa::path(get, path = "/api/v1/audit/events", tag = "Audit",
    params(
        ("category" = Option<AuditCategory>, Query),
        ("source_instance_id" = Option<String>, Query),
        ("source_event_id" = Option<String>, Query),
        ("from" = Option<String>, Query, description = "Inclusive ISO 8601 start time"),
        ("to" = Option<String>, Query, description = "Inclusive ISO 8601 end time"),
        ("namespace" = Option<String>, Query),
        ("actor" = Option<String>, Query),
        ("operation" = Option<String>, Query),
        ("target" = Option<String>, Query),
        ("decision" = Option<AuditDecision>, Query),
        ("reason_code" = Option<String>, Query),
        ("correlation_id" = Option<String>, Query, description = "Request correlation ID for a retained timeline. Results are ordered by sequence, newest first."),
        ("offset" = Option<usize>, Query),
        ("limit" = Option<usize>, Query),
    ),
    responses(
        (status = 200, description = "Audit event page", body = WanakuResponse<AuditPage>),
        (status = 400, description = "Invalid category, decision, offset or limit", body = ManagementErrorResponse),
    )
)]
const fn list_audit_events() {}

#[utoipa::path(get, path = "/api/v1/audit/events/{id}", tag = "Audit",
    params(("id" = String, Path, description = "Audit event ID")),
    responses(
        (status = 200, description = "Audit event", body = WanakuResponse<AuditEvent>),
        (status = 404, description = "Audit event not found", body = ManagementErrorResponse),
    )
)]
const fn get_audit_event() {}

#[utoipa::path(get, path = "/api/v1/audit/schema", tag = "Audit",
    responses((status = 200, description = "Audit schema version", body = serde_json::Value))
)]
const fn get_audit_schema() {}

#[utoipa::path(get, path = "/api/v1/audit/health", tag = "Audit",
    responses((status = 200, description = "Audit store health", body = WanakuResponse<AuditHealth>))
)]
const fn get_audit_health() {}

// -- Info ---------------------------------------------------------------------

/// Server name, version, and public addresses.
#[derive(serde::Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
struct ManagementInfo {
    /// Server package name.
    name: String,
    /// Server version.
    version: String,
    /// Public base URL of the MCP endpoint, from `WANAKU_MCP_PUBLIC_URL`.
    /// `null` when the variable is not set.
    mcp_public_url: Option<String>,
}

#[utoipa::path(get, path = "/api/v1/management/info", tag = "Management",
    responses((status = 200, description = "Server name, version, and public MCP URL", body = WanakuResponse<ManagementInfo>))
)]
const fn get_info() {}

// -- Statistics ---------------------------------------------------------------

#[utoipa::path(get, path = "/api/v1/management/statistics", tag = "Management",
    responses((status = 200, description = "Registry statistics", body = serde_json::Value))
)]
const fn get_statistics() {}

// -- Evaluators ---------------------------------------------------------------

#[utoipa::path(get, path = "/api/v1/evaluators", tag = "Evaluators",
    responses((status = 200, description = "Configured evaluators", body = WanakuResponse<Vec<EvaluatorDef>>))
)]
const fn list_evaluators() {}

#[utoipa::path(get, path = "/api/v1/evaluators/status", tag = "Evaluators",
    params(("namespace" = Option<String>, Query, description = "Namespace name; defaults to default")),
    responses((status = 200, description = "Evaluator status", body = WanakuResponse<EvaluatorStatus>))
)]
const fn get_evaluator_status() {}

#[utoipa::path(put, path = "/api/v1/evaluators", tag = "Evaluators",
    request_body = UpdateEvaluatorsRequest,
    responses(
        (status = 503, description = "Management writer or storage unavailable", body = ManagementErrorResponse),
        (status = 200, description = "Evaluator revision created", body = WanakuResponse<EvaluatorRevisionResponse>),
        (status = 400, description = "Invalid evaluator configuration", body = ManagementErrorResponse),
        (status = 409, description = "Revision conflict", body = ManagementErrorResponse),
        (status = 422, description = "Evaluator configuration rejected", body = ManagementErrorResponse),
    )
)]
const fn update_evaluators() {}

#[utoipa::path(post, path = "/api/v1/evaluators/patronus/models/{model}/install", tag = "Evaluators",
    params(("model" = PatronusModel, Path, description = "Pinned Patronus model to install")),
    responses(
        (status = 503, description = "Management writer or storage unavailable", body = ManagementErrorResponse),
        (status = 200, description = "Verified model directory on the router", body = WanakuResponse<PatronusInstallResponse>),
        (status = 403, description = "Router-side downloads are disabled", body = ManagementErrorResponse),
        (status = 404, description = "Unknown model", body = ManagementErrorResponse),
        (status = 409, description = "Installation in progress", body = ManagementErrorResponse),
        (status = 502, description = "Model installation failed", body = ManagementErrorResponse),
        (status = 500, description = "Installation worker failed", body = ManagementErrorResponse),
    )
)]
const fn install_patronus_model() {}

#[utoipa::path(get, path = "/api/v1/evaluators/patronus/downloads", tag = "Evaluators",
    responses((status = 200, description = "Current download setting", body = WanakuResponse<PatronusDownloads>))
)]
const fn get_patronus_downloads() {}

#[utoipa::path(put, path = "/api/v1/evaluators/patronus/downloads", tag = "Evaluators",
    request_body = PatronusDownloads,
    responses(
        (status = 503, description = "Management writer or storage unavailable", body = ManagementErrorResponse),
        (status = 200, description = "Applied download setting", body = WanakuResponse<PatronusDownloads>),
        (status = 400, description = "Invalid download setting", body = ManagementErrorResponse),
    )
)]
const fn update_patronus_downloads() {}

#[utoipa::path(get, path = "/api/v1/evaluators/llm-connections", tag = "Evaluators",
    responses((status = 200, description = "Evaluator LLM connection names", body = WanakuResponse<Vec<String>>))
)]
const fn list_evaluator_llm_connections() {}

#[utoipa::path(get, path = "/api/v1/evaluators/revisions", tag = "Evaluators",
    responses((status = 200, description = "Evaluator revision history", body = WanakuResponse<Vec<RevisionMetadata>>))
)]
const fn list_evaluator_revisions() {}

#[utoipa::path(get, path = "/api/v1/evaluators/revisions/active", tag = "Evaluators",
    responses((status = 200, description = "Active evaluator revision", body = WanakuResponse<EvaluatorRevisionResponse>), (status = 404, description = "No active evaluator revision", body = ManagementErrorResponse))
)]
const fn get_active_evaluator_revision() {}

#[utoipa::path(get, path = "/api/v1/evaluators/revisions/{id}", tag = "Evaluators",
    params(("id" = u64, Path)),
    responses((status = 200, description = "Evaluator revision", body = WanakuResponse<EvaluatorRevisionResponse>), (status = 404, description = "Evaluator revision not found", body = ManagementErrorResponse))
)]
const fn get_evaluator_revision() {}

#[utoipa::path(post, path = "/api/v1/evaluators/revisions/{id}/activate", tag = "Evaluators",
    params(("id" = u64, Path)), request_body = ActivateEvaluatorRevisionRequest,
    responses(
        (status = 503, description = "Management writer or storage unavailable", body = ManagementErrorResponse),
        (status = 200, description = "Evaluator revision activated", body = WanakuResponse<EvaluatorRevisionResponse>),
        (status = 400, description = "Invalid activation request", body = ManagementErrorResponse),
        (status = 404, description = "Evaluator revision not found", body = ManagementErrorResponse),
        (status = 409, description = "Revision conflict", body = ManagementErrorResponse),
        (status = 422, description = "Evaluator revision rejected", body = ManagementErrorResponse),
    )
)]
const fn activate_evaluator_revision() {}

// -- Action policies ----------------------------------------------------------

#[utoipa::path(get, path = "/api/v1/action-policies", tag = "Action Policies",
    responses((status = 200, description = "Effective action policy", body = WanakuResponse<ActionPolicyRevisionResponse>), (status = 404, description = "No action policy configured", body = ManagementErrorResponse))
)]
const fn get_effective_action_policy() {}

#[utoipa::path(put, path = "/api/v1/action-policies", tag = "Action Policies",
    request_body = UpdateActionPolicyRequest,
    responses(
        (status = 503, description = "Management writer or storage unavailable", body = ManagementErrorResponse),
        (status = 200, description = "Action policy revision created", body = WanakuResponse<ActionPolicyRevisionResponse>),
        (status = 400, description = "Invalid action policy", body = ManagementErrorResponse),
        (status = 409, description = "Revision conflict", body = ManagementErrorResponse),
        (status = 422, description = "Action policy rejected", body = ManagementErrorResponse),
    )
)]
const fn update_action_policy() {}

#[utoipa::path(get, path = "/api/v1/action-policies/revisions", tag = "Action Policies",
    responses((status = 200, description = "Action policy revision history", body = WanakuResponse<Vec<RevisionMetadata>>))
)]
const fn list_action_policy_revisions() {}

#[utoipa::path(get, path = "/api/v1/action-policies/revisions/active", tag = "Action Policies",
    responses((status = 200, description = "Active action policy revision", body = WanakuResponse<ActionPolicyRevisionResponse>), (status = 404, description = "No active action policy revision", body = ManagementErrorResponse))
)]
const fn get_active_action_policy_revision() {}

#[utoipa::path(get, path = "/api/v1/action-policies/revisions/{id}", tag = "Action Policies",
    params(("id" = u64, Path)),
    responses((status = 200, description = "Action policy revision", body = WanakuResponse<ActionPolicyRevisionResponse>), (status = 404, description = "Action policy revision not found", body = ManagementErrorResponse))
)]
const fn get_action_policy_revision() {}

#[utoipa::path(post, path = "/api/v1/action-policies/revisions/{id}/activate", tag = "Action Policies",
    params(("id" = u64, Path)), request_body = ActivatePolicyRevisionRequest,
    responses(
        (status = 503, description = "Management writer or storage unavailable", body = ManagementErrorResponse),
        (status = 200, description = "Action policy revision activated", body = WanakuResponse<ActionPolicyRevisionResponse>),
        (status = 400, description = "Invalid activation request", body = ManagementErrorResponse),
        (status = 404, description = "Action policy revision not found", body = ManagementErrorResponse),
        (status = 409, description = "Revision conflict", body = ManagementErrorResponse),
        (status = 422, description = "Action policy revision rejected", body = ManagementErrorResponse),
    )
)]
const fn activate_action_policy_revision() {}

// -- Plugins ------------------------------------------------------------------

#[utoipa::path(get, path = "/api/v1/plugins", tag = "Plugins",
    responses((status = 200, description = "List discovered plugins", body = WanakuResponse<Vec<PluginManifest>>))
)]
const fn list_plugins() {}

#[utoipa::path(get, path = "/api/v1/plugins/catalog", tag = "Plugins",
    responses(
        (status = 200, description = "Available plugins", body = WanakuResponse<Vec<PluginCatalogEntry>>),
        (status = 502, description = "Catalog unavailable or invalid", body = ManagementErrorResponse),
    )
)]
const fn list_plugin_catalog() {}

#[utoipa::path(post, path = "/api/v1/plugins/install", tag = "Plugins",
    request_body = InstallPluginRequest,
    responses(
        (status = 503, description = "Management writer or storage unavailable", body = ManagementErrorResponse),
        (status = 200, description = "Plugin successfully installed", body = WanakuResponse<InstallPluginResponse>),
        (status = 400, description = "Invalid request or insecure archive", body = ManagementErrorResponse),
        (status = 502, description = "Download failed", body = ManagementErrorResponse),
        (status = 422, description = "Extraction or manifest error", body = ManagementErrorResponse),
    )
)]
const fn install_plugin() {}

#[utoipa::path(put, path = "/api/v1/plugins/{id}/config", tag = "Plugins",
    params(("id" = String, Path, description = "Plugin ID")),
    request_body = ConfigurePluginRequest,
    responses(
        (status = 503, description = "Management writer or storage unavailable", body = ManagementErrorResponse),
        (status = 200, description = "Configuration saved", body = WanakuResponse<serde_json::Value>),
        (status = 400, description = "Invalid configuration", body = ManagementErrorResponse),
        (status = 500, description = "Persistence failed", body = ManagementErrorResponse),
    )
)]
const fn configure_plugin() {}

// -- OpenAPI Aggregation ------------------------------------------------------

struct OptionalActivationBodies;

impl utoipa::Modify for OptionalActivationBodies {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        for path in [
            "/api/v1/evaluators/revisions/{id}/activate",
            "/api/v1/action-policies/revisions/{id}/activate",
            "/api/v1/audit/events",
            "/api/v1/audit/events/{id}",
            "/api/v1/audit/schema",
            "/api/v1/audit/health",
        ] {
            if let Some(utoipa::openapi::RefOr::T(body)) = openapi
                .paths
                .paths
                .get_mut(path)
                .and_then(|item| item.post.as_mut())
                .and_then(|operation| operation.request_body.as_mut())
            {
                body.required = None;
            }
        }
    }
}

#[utoipa::path(post, path = "/api/v1/policy-simulations/validate", tag = "Policy Simulations",
    request_body = ValidationRequest,
    responses((status = 200, description = "Transient validation report", body = WanakuResponse<ValidationReport>),
        (status = 400, description = "Invalid request", body = ManagementErrorResponse),
        (status = 413, description = "Input or result limit exceeded", body = ManagementErrorResponse),
        (status = 408, description = "Simulation duration exceeded", body = ManagementErrorResponse),
        (status = 429, description = "Simulation capacity exhausted", body = ManagementErrorResponse),
        (status = 503, description = "Simulation state unavailable", body = ManagementErrorResponse))
)]
const fn validate_policy_candidate() {}

#[utoipa::path(post, path = "/api/v1/policy-simulations/simulate", tag = "Policy Simulations",
    request_body = SimulationRequest,
    responses((status = 200, description = "Side-effect-free decision report", body = WanakuResponse<SimulationReport>),
        (status = 400, description = "Invalid action or unsupported external execution", body = ManagementErrorResponse),
        (status = 422, description = "Candidate validation failed", body = WanakuResponse<SimulationError>),
        (status = 413, description = "Input or result limit exceeded", body = ManagementErrorResponse),
        (status = 408, description = "Simulation duration exceeded", body = ManagementErrorResponse),
        (status = 503, description = "Simulation state unavailable", body = ManagementErrorResponse),
        (status = 429, description = "Simulation capacity exhausted", body = ManagementErrorResponse))
)]
const fn simulate_policy_action() {}

#[utoipa::path(post, path = "/api/v1/policy-simulations/replays", tag = "Policy Simulations",
    request_body = ReplayRequest,
    responses((status = 202, description = "Bounded replay job accepted", body = WanakuResponse<ReplayJob>),
        (status = 400, description = "Invalid replay request", body = ManagementErrorResponse),
        (status = 413, description = "Input or result limit exceeded", body = ManagementErrorResponse),
        (status = 408, description = "Simulation duration exceeded", body = ManagementErrorResponse),
        (status = 422, description = "Candidate or active configuration validation failed", body = WanakuResponse<SimulationError>),
        (status = 503, description = "Simulation state unavailable", body = ManagementErrorResponse),
        (status = 429, description = "Replay capacity exhausted", body = ManagementErrorResponse))
)]
const fn start_policy_replay() {}

#[utoipa::path(get, path = "/api/v1/policy-simulations/replays/{id}", tag = "Policy Simulations",
    params(("id" = String, Path)),
    responses((status = 200, description = "Replay status and bounded results", body = WanakuResponse<ReplayJob>),
        (status = 404, description = "Replay not found or expired", body = ManagementErrorResponse),
        (status = 503, description = "Simulation state unavailable", body = ManagementErrorResponse))
)]
const fn get_policy_replay() {}

#[utoipa::path(post, path = "/api/v1/policy-simulations/replays/{id}/cancel", tag = "Policy Simulations",
    params(("id" = String, Path)),
    responses((status = 200, description = "Replay cancellation status", body = WanakuResponse<ReplayJob>),
        (status = 404, description = "Replay not found or expired", body = ManagementErrorResponse),
        (status = 503, description = "Simulation state unavailable", body = ManagementErrorResponse))
)]
const fn cancel_policy_replay() {}

#[utoipa::path(delete, path = "/api/v1/policy-simulations/replays/{id}", tag = "Policy Simulations",
    params(("id" = String, Path)),
    responses((status = 200, description = "Replay deleted", body = WanakuResponse<serde_json::Value>),
        (status = 404, description = "Replay not found or expired", body = ManagementErrorResponse),
        (status = 503, description = "Simulation state unavailable", body = ManagementErrorResponse))
)]
const fn delete_policy_replay() {}

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Wanaku API",
        version = "0.3.0",
        description = "Wanaku MCP proxy management API"
    ),
    paths(
        list_conversations, get_conversation_timeline, get_trace_timeline, clear_traces,
        list_agents, get_agent, create_agent, update_agent, delete_agent,
        healthz,
        list_tool_handlers, replace_tool_handlers, get_tool_handler, delete_tool_handler,
        list_tools,
        get_tool,
        delete_tool,
        enable_tool,
        disable_tool,
        list_resources,
        get_resource,
        delete_resource,
        enable_resource,
        disable_resource,
        list_prompts,
        get_prompt,
        delete_prompt,
        enable_prompt,
        disable_prompt,
        list_namespaces,
        get_namespace,
        create_namespace,
        update_namespace,
        delete_namespace,
        list_bindings,
        get_binding,
        create_binding,
        update_binding,
        delete_binding,
        list_forwards,
        get_forward,
        create_forward,
        delete_forward,
        refresh_forward,
        get_metrics,
        ingest_semantic_audit,
        list_audit_events,
        get_audit_event,
        get_audit_schema,
        get_audit_health,
        get_info,
        get_statistics,
        list_evaluators,
        get_evaluator_status,
        update_evaluators,
        install_patronus_model,
        get_patronus_downloads,
        update_patronus_downloads,
        list_evaluator_llm_connections,
        list_evaluator_revisions,
        get_active_evaluator_revision,
        get_evaluator_revision,
        activate_evaluator_revision,
        get_effective_action_policy,
        update_action_policy,
        list_action_policy_revisions,
        get_active_action_policy_revision,
        get_action_policy_revision,
        activate_action_policy_revision,
        list_plugins,
        list_plugin_catalog,
        install_plugin,
        configure_plugin,
        validate_policy_candidate,
        simulate_policy_action,
        start_policy_replay,
        get_policy_replay,
        cancel_policy_replay,
        delete_policy_replay,
    ),
    modifiers(&OptionalActivationBodies),
    components(schemas(
        AgentEntry, AgentView,
        ToolEntry,
        HandlerDefinition, HandlerLimits,
        ResourceEntry,
        PromptEntry,
        PromptArgument,
        PromptMessage,
        ForwardEntry,
        McpServerInfo,
        NamespaceEntry,
        CredentialBinding,
        CredentialPurpose,
        NormalizedOrigin,
        InjectionMechanism,
        BindingRestrictions,
        CacheRules,
        SecretRef,
        MetricsSnapshot,
        GovernanceMetric,
        GovernanceOutcome,
        FilterSnapshot,
        DurationSnapshot,
        EvaluatorSnapshot,
        DecisionSnapshot,
        LlmSnapshot,
        EngineSnapshot,
        SchemaSnapshot,
        WasmSnapshot,
        PipelineSnapshot,
        GaugeSnapshot,
        AuditSource,
        SemanticAuditAcceptance,
        SemanticAuditEnvelope,
        SemanticRecord,
        SemanticResult,
        SemanticSource,
        AuditCategory,
        AuditDecision,
        AuditEvent,
        AuditPage,
        AuditHealth,
        AuditSnapshot,
        EvaluatorDef,
        EvaluatorStatus,
        EvaluatorReadiness,
        TriggerDef,
        LlmDef,
        LlmOperation,
        SystemOneDef,
        SystemOneState,
        NoulDef,
        NoulCriteria,
        OpaDef,
        PatronusDef,
        PatronusInstallResponse,
        PatronusDownloads,
        PatronusModel,
        ProcessorRef,
        UpdateEvaluatorsRequest,
        ActivateEvaluatorRevisionRequest,
        EvaluatorRevisionResponse,
        RevisionMetadata,
        RevisionOrigin,
        ActivationStatus,
        ActionPolicy,
        Rule,
        Effect,
        Selectors,
        TargetType,
        MatchExpression,
        MatchKind,
        Predicate,
        UpdateActionPolicyRequest,
        ActivatePolicyRevisionRequest,
        ActionPolicyRevisionResponse,
        PluginManifest,
        PluginCatalogEntry,
        PluginRequires,
        ServiceRequirement,
        InstallPluginRequest,
        InstallPluginResponse,
        PluginServiceTarget,
        ConfigurePluginRequest,
        ManagementErrorResponse,
        CandidateSelection, SyntheticAction, ValidationRequest, SimulationRequest, ReplayRequest,
        Diagnostic, PolicyIdentity, ValidationReport, StageDecision, SimulationReport,
        ReplayDetail, ReplayJob, SimulationError,
    ))
)]
pub struct ApiDoc;

pub fn openapi_json() -> Vec<u8> {
    let spec = ApiDoc::openapi();
    serde_json::to_vec_pretty(&spec).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversation_trace_paths_expose_paging() {
        let document = serde_json::to_value(ApiDoc::openapi()).unwrap_or_default();
        for path in [
            "/api/v1/conversations",
            "/api/v1/conversations/{id}",
            "/api/v1/traces/{id}",
        ] {
            let operation = &document["paths"][path]["get"];
            let parameters = operation["parameters"].as_array();
            for name in ["offset", "limit"] {
                assert!(
                    parameters
                        .is_some_and(|params| params.iter().any(|param| param["name"] == name))
                );
            }
            assert!(operation["responses"].get("200").is_some());
        }
        assert!(
            document["paths"]["/api/v1/traces"]["delete"]["responses"]
                .get("200")
                .is_some()
        );
    }

    #[test]
    fn conversation_trace_schemas_expose_timing_and_retention() {
        let document = serde_json::to_value(ApiDoc::openapi()).unwrap_or_default();
        let schemas = &document["components"]["schemas"];
        for property in [
            "observed_us",
            "unobserved_us",
            "correlation_incomplete",
            "possibly_partial_trace_ids",
            "retention",
        ] {
            assert!(schemas["Timeline"]["properties"].get(property).is_some());
        }
        for property in ["inclusive_us", "exclusive_us", "parent_span_id", "links"] {
            assert!(schemas["SpanRecord"]["properties"].get(property).is_some());
        }
    }

    #[test]
    fn semantic_audit_contract_has_required_body_and_neutral_observations() {
        let document = serde_json::to_value(ApiDoc::openapi()).unwrap_or_default();
        let endpoint = &document["paths"]["/api/v1/audit/semantic"]["post"];
        assert_eq!(endpoint["requestBody"]["required"], true);
        for status in ["200", "400", "404", "409", "413", "429", "503"] {
            assert!(endpoint["responses"].get(status).is_some());
        }
        for schema in [
            "SemanticAuditEnvelope",
            "SemanticAuditAcceptance",
            "AuditSource",
            "SemanticRecord",
            "SemanticResult",
            "SemanticSource",
        ] {
            assert!(document["components"]["schemas"].get(schema).is_some());
        }
        assert!(
            document["components"]["schemas"]["AuditCategory"]["enum"]
                .as_array()
                .is_some_and(|variants| variants.contains(&serde_json::json!("semantic")))
        );
        assert!(
            document["components"]["schemas"]["AuditDecision"]["enum"]
                .as_array()
                .is_some_and(|variants| variants.contains(&serde_json::json!("observed")))
        );
        assert_eq!(
            document["components"]["schemas"]["SemanticAuditEnvelope"]["additionalProperties"],
            false
        );
    }

    #[test]
    fn audit_schema_exposes_routing_evidence() {
        let document = serde_json::to_value(ApiDoc::openapi()).unwrap_or_default();
        let categories = &document["components"]["schemas"]["AuditCategory"]["enum"];
        assert!(
            categories
                .as_array()
                .is_some_and(|values| values.contains(&serde_json::json!("routing")))
        );
    }

    #[test]
    fn simulation_contracts_are_transient_and_versioned() {
        let value = serde_json::to_value(ApiDoc::openapi()).unwrap_or_default();
        for (path, method, status) in [
            ("/api/v1/policy-simulations/validate", "post", "200"),
            ("/api/v1/policy-simulations/simulate", "post", "200"),
            ("/api/v1/policy-simulations/replays", "post", "202"),
            ("/api/v1/policy-simulations/replays/{id}", "get", "200"),
            ("/api/v1/policy-simulations/replays/{id}", "delete", "200"),
            (
                "/api/v1/policy-simulations/replays/{id}/cancel",
                "post",
                "200",
            ),
        ] {
            let escaped = path.replace('/', "~1");
            assert!(
                value
                    .pointer(&format!("/paths/{escaped}/{method}/responses/{status}"))
                    .is_some()
            );
        }
    }

    #[test]
    fn replay_validation_errors_include_active_baseline_reports() {
        let value = serde_json::to_value(ApiDoc::openapi()).unwrap_or_default();
        let response =
            &value["paths"]["/api/v1/policy-simulations/replays"]["post"]["responses"]["422"];
        assert_eq!(
            response["description"],
            "Candidate or active configuration validation failed"
        );
        assert_eq!(
            response["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/WanakuResponse_SimulationError"
        );
        let validation =
            &value["components"]["schemas"]["SimulationError"]["properties"]["validation"]["oneOf"];
        assert!(validation.as_array().is_some_and(|schemas| {
            schemas
                .iter()
                .any(|schema| schema["$ref"] == "#/components/schemas/ValidationReport")
        }));
    }

    #[test]
    fn simulation_reports_have_version_and_patch_fields() {
        let value = serde_json::to_value(ApiDoc::openapi()).unwrap_or_default();
        for schema in ["ValidationReport", "SimulationReport", "ReplayJob"] {
            assert!(
                value
                    .pointer(&format!(
                        "/components/schemas/{schema}/properties/schema_version"
                    ))
                    .is_some()
            );
        }
        assert!(
            value
                .pointer("/components/schemas/CandidateSelection/properties/policy_patch")
                .is_some()
        );
    }

    #[test]
    fn agents_have_crud_contracts_and_proxy_views() {
        let value = serde_json::to_value(ApiDoc::openapi()).unwrap_or_default();
        for path in ["/api/v1/agents", "/api/v1/agents/{namespace}/{name}"] {
            assert!(value["paths"].get(path).is_some());
        }
        assert!(
            value
                .pointer("/components/schemas/AgentView/properties/proxyUrl")
                .is_some()
        );
        assert!(
            value
                .pointer("/components/schemas/AgentEntry/properties/proxyUrl")
                .is_none()
        );
        assert!(
            value
                .pointer("/components/schemas/AgentEntry/properties/cardAddress")
                .is_some()
        );
    }

    async fn dispatch_namespace(
        registry: &wanaku_infra::registry::RuntimeRegistry,
        method: &str,
        path: &str,
        body: Option<&str>,
    ) -> (u16, serde_json::Value) {
        let headers = http::HeaderMap::new();
        let ctx = wanaku_types::feature::HttpContext::new(method, path, None, body, &headers);
        let broker = wanaku_infra::credentials::CredentialBroker::new(
            wanaku_types::credentials::ResolverRegistry::new(),
        );
        let response = crate::management::dispatch(&ctx, registry, &broker, None, &[]).await;
        let parsed = serde_json::from_slice(response.body()).unwrap_or_default();
        (response.status().as_u16(), parsed)
    }

    fn schema_properties(value: &serde_json::Value, schema: &str) -> Vec<String> {
        let mut properties: Vec<String> = value["components"]["schemas"][schema]["properties"]
            .as_object()
            .map(|properties| properties.keys().cloned().collect())
            .unwrap_or_default();
        properties.sort();
        properties
    }

    fn body_keys(body: &serde_json::Value) -> Vec<String> {
        let mut keys: Vec<String> = body
            .as_object()
            .map(|object| object.keys().cloned().collect())
            .unwrap_or_default();
        keys.sort();
        keys
    }

    const TEAM: &str = r#"{"name":"team","labels":{"tier":"gold"}}"#;

    const NAMESPACES: &str = "/api/v1/namespaces";
    const NAMESPACE: &str = "/api/v1/namespaces/{name}";
    const TEAM_PATH: &str = "/api/v1/namespaces/team";

    /// Implemented namespace operations: method, documented path, runtime path, body.
    /// The rows run in order against one registry.
    const NAMESPACE_CRUD: [(&str, &str, &str, Option<&str>); 5] = [
        ("post", NAMESPACES, NAMESPACES, Some(TEAM)),
        ("get", NAMESPACES, NAMESPACES, None),
        ("get", NAMESPACE, TEAM_PATH, None),
        ("put", NAMESPACE, TEAM_PATH, Some(TEAM)),
        ("delete", NAMESPACE, TEAM_PATH, None),
    ];

    #[test]
    fn namespace_crud_methods_match_documented_operations() {
        let value = serde_json::to_value(ApiDoc::openapi()).unwrap_or_default();
        for (method, template, _, _) in NAMESPACE_CRUD {
            assert!(
                value["paths"][template].get(method).is_some(),
                "{method} {template} is implemented but not documented"
            );
        }
        for template in [NAMESPACES, NAMESPACE] {
            for method in value["paths"][template]
                .as_object()
                .into_iter()
                .flat_map(|item| item.keys())
            {
                assert!(
                    NAMESPACE_CRUD
                        .iter()
                        .any(|row| row.0 == method && row.1 == template),
                    "{method} {template} is documented but not implemented"
                );
            }
        }
    }

    #[tokio::test]
    async fn namespace_crud_methods_succeed_at_runtime() {
        let registry = wanaku_infra::registry::RuntimeRegistry::new();
        for (method, _, path, body) in NAMESPACE_CRUD {
            let (status, _) =
                dispatch_namespace(&registry, &method.to_uppercase(), path, body).await;
            assert_eq!(status, 200, "{method} {path} failed at runtime");
        }
    }

    #[test]
    fn namespace_update_contract_is_published() {
        let value = serde_json::to_value(ApiDoc::openapi()).unwrap_or_default();
        let operation = &value["paths"][NAMESPACE]["put"];
        assert_eq!(operation["requestBody"]["required"], true);
        let schema_ref = |pointer: &str| operation.pointer(pointer).cloned().unwrap_or_default();
        assert_eq!(
            schema_ref("/requestBody/content/application~1json/schema/$ref"),
            "#/components/schemas/NamespaceEntry"
        );
        assert_eq!(
            schema_ref("/responses/200/content/application~1json/schema/$ref"),
            "#/components/schemas/WanakuResponse_NamespaceEntry"
        );
        assert_eq!(
            schema_ref("/responses/400/content/application~1json/schema/$ref"),
            "#/components/schemas/ManagementErrorResponse"
        );
    }

    #[tokio::test]
    async fn info_response_matches_runtime() {
        let value = serde_json::to_value(ApiDoc::openapi()).unwrap_or_default();
        assert_eq!(
            value
                .pointer("/paths/~1api~1v1~1management~1info/get/responses/200/content/application~1json/schema/$ref")
                .cloned()
                .unwrap_or_default(),
            "#/components/schemas/WanakuResponse_ManagementInfo"
        );
        let registry = wanaku_infra::registry::RuntimeRegistry::new();
        let (status, response) =
            dispatch_namespace(&registry, "GET", "/api/v1/management/info", None).await;
        assert_eq!(status, 200);
        assert_eq!(
            body_keys(&response["data"]),
            schema_properties(&value, "ManagementInfo")
        );
    }

    #[tokio::test]
    async fn virtual_namespace_members_match_schema_and_runtime_validation() {
        let value = serde_json::to_value(ApiDoc::openapi()).unwrap_or_default();
        assert!(schema_properties(&value, "NamespaceEntry").contains(&"members".to_owned()));
        assert!(value["paths"][NAMESPACE]["delete"]["responses"]["409"].is_object());
        let registry = wanaku_infra::registry::RuntimeRegistry::new();
        let (status, _) = dispatch_namespace(&registry, "POST", NAMESPACES, Some(TEAM)).await;
        assert_eq!(status, 200);
        let body = r#"{"name":"integration","targets":["team"]}"#;
        let (status, response) =
            dispatch_namespace(&registry, "POST", NAMESPACES, Some(body)).await;
        assert_eq!(status, 200);
        assert_eq!(response["data"]["members"], serde_json::json!(["team"]));
        let path = "/api/v1/namespaces/integration";
        let invalid = r#"{"name":"integration","members":["missing"]}"#;
        let (status, _) = dispatch_namespace(&registry, "PUT", path, Some(invalid)).await;
        assert_eq!(status, 400);
        let (_, stored) = dispatch_namespace(&registry, "GET", path, None).await;
        assert_eq!(stored["data"]["members"], serde_json::json!(["team"]));
        let (status, _) = dispatch_namespace(&registry, "DELETE", TEAM_PATH, None).await;
        assert_eq!(status, 409);
        let (status, _) = dispatch_namespace(&registry, "DELETE", path, None).await;
        assert_eq!(status, 200);
        let (status, _) = dispatch_namespace(&registry, "DELETE", TEAM_PATH, None).await;
        assert_eq!(status, 200);
    }

    #[tokio::test]
    async fn namespace_update_response_matches_runtime() {
        let value = serde_json::to_value(ApiDoc::openapi()).unwrap_or_default();
        let registry = wanaku_infra::registry::RuntimeRegistry::new();
        let path = TEAM_PATH;
        let body = r#"{"name":"other","labels":{"tier":"gold"},"audience":"api"}"#;
        let (status, response) = dispatch_namespace(&registry, "PUT", path, Some(body)).await;
        assert_eq!(status, 200);
        let envelope = schema_properties(&value, "WanakuResponse_NamespaceEntry");
        assert_eq!(body_keys(&response), envelope);
        let documented = schema_properties(&value, "NamespaceEntry");
        assert!(
            body_keys(&response["data"])
                .iter()
                .all(|key| documented.contains(key))
        );
        assert_eq!(
            response["data"]["name"], "team",
            "path name takes precedence"
        );
        assert_eq!(response["data"]["audience"], "api");
        let (_, stored) = dispatch_namespace(&registry, "GET", path, None).await;
        assert_eq!(stored["data"], response["data"]);
        let (status, _) =
            dispatch_namespace(&registry, "GET", "/api/v1/namespaces/other", None).await;
        assert_eq!(status, 404, "body name must not create a namespace");
    }

    #[tokio::test]
    async fn namespace_update_rejects_bad_input_without_changes() {
        let value = serde_json::to_value(ApiDoc::openapi()).unwrap_or_default();
        let error_schema = schema_properties(&value, "ManagementErrorResponse");
        let registry = wanaku_infra::registry::RuntimeRegistry::new();
        let path = TEAM_PATH;
        dispatch_namespace(&registry, "PUT", path, Some(TEAM)).await;
        let invalid = "/api/v1/namespaces/Bad_Name";
        for (case, path, body) in [
            ("malformed JSON", path, Some("{not json")),
            ("missing name field", path, Some(r#"{"labels":{}}"#)),
            ("missing body", path, None),
            ("invalid path name", invalid, Some(r#"{"name":"bad"}"#)),
        ] {
            let (status, response) = dispatch_namespace(&registry, "PUT", path, body).await;
            assert_eq!(status, 400, "{case}");
            assert_eq!(body_keys(&response), error_schema, "{case}");
            assert!(
                response["error"].is_string() && response["data"].is_null(),
                "{case}"
            );
        }
        let (_, stored) = dispatch_namespace(&registry, "GET", path, None).await;
        assert_eq!(
            stored["data"]["labels"]["tier"], "gold",
            "failed PUT keeps the entry"
        );
        let (status, _) = dispatch_namespace(&registry, "GET", invalid, None).await;
        assert_eq!(status, 404, "invalid path name must not be stored");
    }

    #[test]
    fn create_and_filter_routes_document_validation_errors() {
        let value = serde_json::to_value(ApiDoc::openapi()).unwrap_or_default();
        let error = "#/components/schemas/ManagementErrorResponse";
        for (path, method, status) in [
            ("/api/v1/namespaces", "post", "409"),
            ("/api/v1/forwards", "post", "400"),
            ("/api/v1/forwards", "post", "503"),
            ("/api/v1/action-policies", "put", "503"),
            ("/api/v1/evaluators", "put", "503"),
            ("/api/v1/forwards", "post", "409"),
            ("/api/v1/audit/events", "get", "400"),
        ] {
            assert_eq!(
                value["paths"][path][method]["responses"][status]["content"]["application/json"]["schema"]
                    ["$ref"],
                error,
                "{method} {path} {status}"
            );
        }
    }

    #[test]
    fn agents_document_labels_and_conditional_delete() {
        let value = serde_json::to_value(ApiDoc::openapi()).unwrap_or_default();
        for schema in ["AgentEntry", "AgentView"] {
            assert!(
                value
                    .pointer(&format!("/components/schemas/{schema}/properties/labels"))
                    .is_some()
            );
        }
        let delete = &value["paths"]["/api/v1/agents/{namespace}/{name}"]["delete"];
        assert!(
            delete["description"]
                .as_str()
                .is_some_and(|d| d.contains("label.<key>"))
        );
        assert!(
            delete["responses"]["409"]["description"]
                .as_str()
                .is_some_and(|d| d.contains("precondition"))
        );
    }

    #[test]
    fn tool_list_documents_forwarded_uri() {
        let value = serde_json::to_value(ApiDoc::openapi()).unwrap_or_default();
        assert!(
            value
                .pointer("/paths/~1api~1v1~1tools/get/responses/200/description")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|text| text.contains("Wanaku MCP endpoint"))
        );
    }

    #[test]
    fn forward_delete_documents_label_precondition_conflict() {
        let value = serde_json::to_value(ApiDoc::openapi()).unwrap_or_default();
        let delete = &value["paths"]["/api/v1/forwards/{name}"]["delete"];
        assert!(delete["description"].as_str().is_some_and(|d| {
            d.contains("label.<key>")
                && d.contains("prevents pending tool calls from submitting an upstream HTTP POST")
                && d.contains("can complete independently")
        }));
        assert_eq!(
            delete["responses"]["409"]["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/ManagementErrorResponse"
        );
    }

    #[test]
    fn forward_refresh_documents_discovery_conflict() {
        let value = serde_json::to_value(ApiDoc::openapi()).unwrap_or_default();
        let refresh = &value["paths"]["/api/v1/forwards/{name}/refreshes"]["post"];
        assert_eq!(
            refresh["responses"]["409"]["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/ManagementErrorResponse"
        );
    }

    #[test]
    fn every_response_has_description() {
        let value = serde_json::to_value(ApiDoc::openapi()).unwrap_or_default();
        let paths = value["paths"].as_object().cloned().unwrap_or_default();
        assert!(!paths.is_empty());
        for (path, item) in paths {
            for (method, operation) in item.as_object().cloned().unwrap_or_default() {
                let responses = operation["responses"]
                    .as_object()
                    .cloned()
                    .unwrap_or_default();
                for (status, response) in responses {
                    assert!(
                        response["description"].is_string(),
                        "{method} {path} {status} has no description"
                    );
                }
            }
        }
    }

    #[test]
    fn action_policy_accepts_agent_targets() {
        let value = serde_json::to_value(ApiDoc::openapi()).unwrap_or_default();
        assert_eq!(
            value.pointer("/components/schemas/TargetType/enum"),
            Some(&serde_json::json!(["tool", "resource", "prompt", "agent"]))
        );
    }

    /// Evaluator, action-policy, and plugin routes.
    const GOVERNANCE_PATHS: [&str; 18] = [
        "/api/v1/evaluators",
        "/api/v1/evaluators/status",
        "/api/v1/evaluators/llm-connections",
        "/api/v1/evaluators/patronus/models/{model}/install",
        "/api/v1/evaluators/patronus/downloads",
        "/api/v1/evaluators/revisions",
        "/api/v1/evaluators/revisions/active",
        "/api/v1/evaluators/revisions/{id}",
        "/api/v1/evaluators/revisions/{id}/activate",
        "/api/v1/action-policies",
        "/api/v1/action-policies/revisions",
        "/api/v1/action-policies/revisions/active",
        "/api/v1/action-policies/revisions/{id}",
        "/api/v1/action-policies/revisions/{id}/activate",
        "/api/v1/plugins",
        "/api/v1/plugins/catalog",
        "/api/v1/plugins/install",
        "/api/v1/plugins/{id}/config",
    ];

    /// Plugin, evaluator, action-policy, error, and audit schemas.
    const GOVERNANCE_SCHEMAS: [&str; 24] = [
        "PluginManifest",
        "PluginCatalogEntry",
        "InstallPluginRequest",
        "ConfigurePluginRequest",
        "EvaluatorDef",
        "OpaDef",
        "PatronusDef",
        "PatronusInstallResponse",
        "PatronusDownloads",
        "PatronusModel",
        "EvaluatorStatus",
        "EvaluatorReadiness",
        "GovernanceMetric",
        "UpdateEvaluatorsRequest",
        "EvaluatorRevisionResponse",
        "ActionPolicy",
        "Predicate",
        "UpdateActionPolicyRequest",
        "ActionPolicyRevisionResponse",
        "RevisionMetadata",
        "ManagementErrorResponse",
        "AuditEvent",
        "AuditPage",
        "AuditHealth",
    ];

    fn assert_has_schemas(value: &serde_json::Value, names: &[&str]) {
        let schemas = value
            .pointer("/components/schemas")
            .and_then(serde_json::Value::as_object);
        for schema in names {
            assert!(
                schemas.is_some_and(|schemas| schemas.contains_key(*schema)),
                "missing {schema}"
            );
        }
    }

    #[test]
    fn includes_evaluator_and_action_policy_contracts() {
        let document = ApiDoc::openapi();
        let value = serde_json::to_value(document).unwrap_or_default();
        let paths = value.get("paths").and_then(serde_json::Value::as_object);

        for path in GOVERNANCE_PATHS {
            assert!(
                paths.is_some_and(|paths| paths.contains_key(path)),
                "missing {path}"
            );
        }
        assert_has_schemas(&value, &GOVERNANCE_SCHEMAS);
    }

    #[test]
    fn includes_enable_and_disable_contracts() {
        let value = serde_json::to_value(ApiDoc::openapi()).unwrap_or_default();
        for kind in ["tools", "resources", "prompts"] {
            for action in ["enable", "disable"] {
                let pointer = format!("/paths/~1api~1v1~1{kind}~1{{name}}~1{action}/put");
                assert!(value.pointer(&pointer).is_some(), "missing {pointer}");
            }
        }
        for schema in ["ToolEntry", "ResourceEntry", "PromptEntry"] {
            let schema = &value["components"]["schemas"][schema];
            let exposes_enabled =
                |schema: &serde_json::Value| schema.pointer("/properties/enabled").is_some();
            assert!(
                exposes_enabled(schema)
                    || schema
                        .get("allOf")
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|parts| parts.iter().any(exposes_enabled)),
                "{schema} must expose enabled"
            );
        }
    }

    #[test]
    fn single_entry_routes_accept_an_optional_namespace() {
        let value = serde_json::to_value(ApiDoc::openapi()).unwrap_or_default();
        for kind in ["tools", "resources", "prompts"] {
            for (suffix, method) in [
                ("", "get"),
                ("", "delete"),
                ("~1enable", "put"),
                ("~1disable", "put"),
            ] {
                let pointer =
                    format!("/paths/~1api~1v1~1{kind}~1{{name}}{suffix}/{method}/parameters");
                let parameters = value.pointer(&pointer).and_then(|p| p.as_array());
                let namespace = parameters
                    .and_then(|p| p.iter().find(|p| p["name"] == "namespace"))
                    .unwrap_or(&serde_json::Value::Null);
                assert_eq!(namespace["in"], "query", "{pointer}");
                assert_eq!(namespace["required"], false, "{pointer}");
            }
        }
    }

    #[test]
    fn evaluator_status_and_shared_failure_contract() {
        let value = serde_json::to_value(ApiDoc::openapi()).unwrap_or_default();
        assert!(
            value
                .pointer("/components/schemas/EvaluatorDef/properties/on_error")
                .is_none()
        );
        assert_eq!(
            value.pointer("/components/schemas/EvaluatorReadiness/enum"),
            Some(&serde_json::json!([
                "ready",
                "degraded",
                "invalid",
                "unconfigured",
                "disabled"
            ]))
        );
        assert!(
            value
                .pointer("/components/schemas/MetricsSnapshot/properties/evaluator_governance")
                .is_some()
        );
    }

    /// Each binding mutation with its documented response statuses.
    const BINDING_MUTATIONS: [(&str, &str, &[&str]); 3] = [
        (
            "/api/v1/bindings",
            "post",
            &["201", "400", "409", "413", "503"],
        ),
        (
            "/api/v1/bindings/{id}",
            "put",
            &["200", "400", "404", "409", "413", "503"],
        ),
        ("/api/v1/bindings/{id}", "delete", &["200", "404", "503"]),
    ];

    #[test]
    fn includes_credential_binding_mutations() {
        let value = serde_json::to_value(ApiDoc::openapi()).unwrap_or_default();
        for (path, method, statuses) in BINDING_MUTATIONS {
            let operation = &value["paths"][path][method];
            for status in statuses {
                assert!(
                    operation["responses"][status].is_object(),
                    "missing {method} {path} {status}"
                );
            }
            if matches!(method, "post" | "put") {
                assert_eq!(
                    operation["requestBody"]["content"]["application/json"]["schema"]["$ref"],
                    "#/components/schemas/CredentialBinding"
                );
            }
        }
    }

    #[test]
    fn includes_credential_binding_contracts() {
        let value = serde_json::to_value(ApiDoc::openapi()).unwrap_or_default();

        for path in ["/api/v1/bindings", "/api/v1/bindings/{id}"] {
            assert!(
                value["paths"][path]["get"].is_object(),
                "missing GET {path}"
            );
        }

        assert_has_schemas(
            &value,
            &[
                "CredentialBinding",
                "CredentialPurpose",
                "NormalizedOrigin",
                "InjectionMechanism",
                "BindingRestrictions",
                "CacheRules",
                "SecretRef",
            ],
        );
        assert_binding_schema_hides_secrets(&value);
    }

    fn assert_binding_schema_hides_secrets(value: &serde_json::Value) {
        let schemas = value
            .pointer("/components/schemas")
            .and_then(serde_json::Value::as_object);

        // A SecretRef serializes as the opaque string "<scheme>:<path>", so its
        // schema must be a string, not an object with scheme/path properties.
        assert_eq!(
            value.pointer("/components/schemas/SecretRef/type"),
            Some(&serde_json::Value::String("string".to_owned())),
            "SecretRef must be a string schema matching its wire format"
        );

        // The binding schema must never expose resolved secret material. It
        // carries only opaque secret references (`secretRefs`).
        assert!(
            !schemas.is_some_and(|schemas| schemas.contains_key("SecretMaterial")),
            "secret material must not appear in the OpenAPI schema"
        );
        let binding = value
            .pointer("/components/schemas/CredentialBinding/properties")
            .and_then(serde_json::Value::as_object);
        assert!(
            binding.is_some_and(|properties| properties.contains_key("secretRefs")),
            "binding must expose opaque secret references"
        );
        assert!(
            binding.is_some_and(|properties| !properties.contains_key("cache_generation")),
            "the cache generation is internal"
        );
    }

    #[test]
    fn wasm_handler_contracts_cover_lifecycle_and_complete_tool_definitions() {
        let value = serde_json::to_value(ApiDoc::openapi()).unwrap_or_default();
        for (path, methods) in [
            ("/api/v1/tool-handlers", &["get", "put"][..]),
            (
                "/api/v1/tool-handlers/{namespace}/{name}",
                &["get", "delete"][..],
            ),
        ] {
            let operations = &value["paths"][path];
            for method in methods {
                assert!(operations.get(*method).is_some(), "missing {method} {path}");
                assert!(operations[*method]["responses"]["200"].is_object());
            }
        }
        let definition = &value["components"]["schemas"]["HandlerDefinition"];
        for field in ["tool", "path", "allowed_namespaces", "limits"] {
            assert!(
                definition["properties"].get(field).is_some(),
                "missing handler field {field}"
            );
        }
        // Tool metadata uses serde flatten; utoipa can represent it with allOf.
        let tool = value["components"]["schemas"]["ToolEntry"].to_string();
        assert!(tool.contains("inputSchema"));
        let metadata = value["components"]["schemas"]["ToolDefinitionMetadata"].to_string();
        for field in ["outputSchema", "annotations", "_meta", "title"] {
            assert!(
                tool.contains(field) || metadata.contains(field),
                "missing MCP field {field}"
            );
        }
    }

    /// The POST body of `path` is optional and refers to one schema.
    fn assert_optional_request_body(value: &serde_json::Value, path: &str) {
        assert_eq!(
            value.pointer(&format!(
                "/paths/{}/post/requestBody/required",
                path.replace('~', "~0").replace('/', "~1")
            )),
            None,
            "{path} request body must be optional"
        );
        let schema = value.pointer(&format!(
            "/paths/{}/post/requestBody/content/application~1json/schema",
            path.replace('~', "~0").replace('/', "~1")
        ));
        assert!(schema.and_then(|schema| schema.get("$ref")).is_some());
        assert!(schema.and_then(|schema| schema.get("oneOf")).is_none());
    }

    #[test]
    fn feature_contracts_match_the_management_wire_format() {
        let value = serde_json::to_value(ApiDoc::openapi()).unwrap_or_default();

        for path in [
            "/api/v1/evaluators/revisions/{id}/activate",
            "/api/v1/action-policies/revisions/{id}/activate",
        ] {
            assert_optional_request_body(&value, path);
        }

        let response_ref = value
            .pointer("/paths/~1api~1v1~1evaluators/get/responses/200/content/application~1json/schema/$ref")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        assert!(response_ref.contains("WanakuResponse"));

        let llm = value
            .pointer("/components/schemas/LlmDef/properties")
            .and_then(serde_json::Value::as_object);
        assert!(llm.is_some_and(|properties| properties.contains_key("connection")));
        for secret in ["api_key", "model", "url"] {
            assert!(!llm.is_some_and(|properties| properties.contains_key(secret)));
        }
    }
}
