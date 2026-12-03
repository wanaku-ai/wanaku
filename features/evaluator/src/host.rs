use wasmtime::component::{HasSelf, bindgen};

bindgen!({
    path: "wit/evaluator.wit",
    world: "evaluator-action",
});

pub use wanaku::evaluator::types;

use wanaku_infra::registry::RuntimeRegistry;
use wanaku_types::interactions::InMemoryInteractionStore;
use wanaku_types::registry::{ToolRegistry, validate_namespace_name};

use std::sync::Arc;

use crate::action::ActionResult;
use crate::schema::CompiledSchema;
use crate::scope::{AuthorizedScope, ToolCopyGrant};

/// Host state available to the WASM guest during evaluation.
pub struct HostState {
    pub scope: AuthorizedScope,
    pub copy_grant: Option<ToolCopyGrant>,
    pub registry: RuntimeRegistry,
    pub interactions: InMemoryInteractionStore,
    pub action: ActionResult,
    pub allow_side_effects: bool,
    pub mode: crate::engine::ExecutionMode,
    pub side_effects_suppressed: bool,
    pub evaluator_name: String,
    pub compiled_schema: Option<Arc<CompiledSchema>>,
    pub wasi_ctx: wasmtime_wasi::WasiCtx,
    pub limits: wasmtime::StoreLimits,
    pub wasi_table: wasmtime::component::ResourceTable,
}

impl wanaku::evaluator::registry::Host for HostState {
    fn list_tools(&mut self) -> Vec<types::ToolEntry> {
        if self.mode == crate::engine::ExecutionMode::Simulation {
            self.side_effects_suppressed = true;
            return Vec::new();
        }
        self.scope
            .tools(&self.registry)
            .into_iter()
            .map(tool_entry_to_wit)
            .collect()
    }

    fn list_tools_in_namespace(&mut self, namespace: String) -> Vec<types::ToolEntry> {
        if self.mode != crate::engine::ExecutionMode::Simulation
            && self.scope.namespace() != Some(namespace.as_str())
        {
            return Vec::new();
        }
        self.list_tools()
    }

    fn get_tool(&mut self, name: String) -> Option<types::ToolEntry> {
        if self.mode == crate::engine::ExecutionMode::Simulation {
            self.side_effects_suppressed = true;
            return None;
        }
        self.scope
            .tool(&self.registry, &name)
            .map(tool_entry_to_wit)
    }

    fn copy_tool_to_namespace(&mut self, tool_name: String, target_namespace: String) -> bool {
        if !self.allow_side_effects || self.mode == crate::engine::ExecutionMode::Simulation {
            self.side_effects_suppressed = true;
            return false;
        }
        let authorized = self.copy_grant.as_ref().is_some_and(|grant| {
            self.scope.namespace() == Some(grant.source_namespace.as_str())
                && validate_namespace_name(&grant.source_namespace).is_ok()
                && grant.tool_name == tool_name
                && grant.target_namespace == target_namespace
        });
        if !authorized || validate_namespace_name(&target_namespace).is_err() {
            return false;
        }
        match self.scope.tool(&self.registry, &tool_name) {
            Some(mut tool) => {
                tool.namespace = Some(target_namespace);
                // Never replace a tool that another owner holds in the target.
                self.registry
                    .register_tools_unless_taken(vec![tool])
                    .is_empty()
            }
            None => false,
        }
    }
}

impl wanaku::evaluator::conversation::Host for HostState {
    fn get_history(&mut self, conversation_id: String) -> Vec<types::Message> {
        if self.mode == crate::engine::ExecutionMode::Simulation {
            self.side_effects_suppressed = true;
            return Vec::new();
        }
        let interactions = self.scope.history(&self.interactions, &conversation_id);
        let mut messages = Vec::new();

        for interaction in &interactions {
            if let Some(msg_array) = interaction
                .request_body
                .get("messages")
                .and_then(|m| m.as_array())
            {
                for msg in msg_array {
                    let role = msg
                        .get("role")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("unknown")
                        .to_owned();
                    let content = msg
                        .get("content")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    if !content.is_empty() {
                        messages.push(types::Message { role, content });
                    }
                }
            }
        }

        messages
    }
}

impl wanaku::evaluator::response::Host for HostState {
    fn pass(&mut self) {
        self.action = ActionResult::Pass;
    }

    fn block(&mut self, reason: String) {
        self.action = ActionResult::Block(reason);
    }

    fn warn(&mut self, message: String) {
        self.action = ActionResult::Warn(message);
    }

    fn filter_tools(&mut self, tool_names: Vec<String>) {
        self.action = ActionResult::FilterTools(tool_names);
    }

    fn reject_malformed(&mut self, reason: String) {
        self.action = ActionResult::RejectMalformed(reason);
    }

    fn set_metadata(&mut self, key: String, value: String) {
        self.action = ActionResult::SetMetadata(key, value);
    }
}

impl wanaku::evaluator::validation::Host for HostState {
    fn verify_llm_result(&mut self, raw: String) -> Result<String, String> {
        let Some(schema) = &self.compiled_schema else {
            return Ok(raw);
        };
        schema.validate(&raw).map(|()| raw)
    }
}

impl wanaku::evaluator::log::Host for HostState {
    fn info(&mut self, message: String) {
        if self.mode == crate::engine::ExecutionMode::Production {
            tracing::info!(evaluator = %self.evaluator_name, "{message}");
        }
    }

    fn warn(&mut self, message: String) {
        if self.mode == crate::engine::ExecutionMode::Production {
            tracing::warn!(evaluator = %self.evaluator_name, "{message}");
        }
    }

    fn error(&mut self, message: String) {
        if self.mode == crate::engine::ExecutionMode::Production {
            tracing::error!(evaluator = %self.evaluator_name, "{message}");
        }
    }
}

impl wanaku::evaluator::types::Host for HostState {}

/// Link the evaluator action bindings using HasSelf (no projection needed).
pub fn link(linker: &mut wasmtime::component::Linker<HostState>) -> Result<(), String> {
    EvaluatorAction::add_to_linker::<_, HasSelf<HostState>>(linker, |state| state)
        .map_err(|e| format!("failed to link host functions: {e}"))
}

fn tool_entry_to_wit(t: wanaku_types::registry::ToolEntry) -> types::ToolEntry {
    types::ToolEntry {
        name: t.name,
        description: t.description,
        uri: t.uri,
        tool_type: t.type_,
        namespace: t.namespace,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    use http::StatusCode;
    use wanaku::evaluator::conversation::Host as _;
    use wanaku::evaluator::registry::Host as _;
    use wanaku::evaluator::response::Host as _;
    use wanaku::evaluator::validation::Host as _;
    use wanaku_types::interactions::{Interaction, InteractionOwner};
    use wanaku_types::registry::DEFAULT_NAMESPACE;

    fn host_state() -> HostState {
        HostState {
            scope: AuthorizedScope::new(Some(DEFAULT_NAMESPACE), Some(b"alice")),
            copy_grant: None,
            registry: RuntimeRegistry::new(),
            interactions: InMemoryInteractionStore::new(16),
            action: ActionResult::Pass,
            allow_side_effects: true,
            mode: crate::engine::ExecutionMode::Production,
            side_effects_suppressed: false,
            evaluator_name: "test-eval".to_owned(),
            compiled_schema: None,
            wasi_ctx: wasmtime_wasi::WasiCtxBuilder::new().build(),
            limits: wasmtime::StoreLimitsBuilder::new().build(),
            wasi_table: wasmtime::component::ResourceTable::new(),
        }
    }

    fn sample_tool(name: &str) -> wanaku_types::registry::ToolEntry {
        wanaku_types::registry::ToolEntry {
            name: name.to_owned(),
            description: "desc".to_owned(),
            uri: "uri".to_owned(),
            type_: "http".to_owned(),
            mcp: Default::default(),
            input_schema: serde_json::Value::Null,
            labels: HashMap::new(),
            id: None,
            namespace: None,
            forward_id: None,
            enabled: true,
        }
    }

    // ---- response action setters ----

    #[test]
    fn response_pass_sets_pass() {
        let mut state = host_state();
        state.block("bad".to_owned());
        state.pass();
        assert!(matches!(state.action, ActionResult::Pass));
    }

    #[test]
    fn response_block_sets_block_with_reason() {
        let mut state = host_state();
        state.block("policy violation".to_owned());
        assert!(matches!(state.action, ActionResult::Block(r) if r == "policy violation"));
    }

    #[test]
    fn response_warn_sets_warn() {
        let mut state = host_state();
        state.warn("heads up".to_owned());
        assert!(matches!(state.action, ActionResult::Warn(m) if m == "heads up"));
    }

    #[test]
    fn response_filter_tools_sets_filter() {
        let mut state = host_state();
        state.filter_tools(vec!["a".to_owned(), "b".to_owned()]);
        assert!(
            matches!(state.action, ActionResult::FilterTools(names) if names == vec!["a", "b"])
        );
    }

    #[test]
    fn response_reject_malformed_sets_reject() {
        let mut state = host_state();
        state.reject_malformed("bad json".to_owned());
        assert!(matches!(state.action, ActionResult::RejectMalformed(r) if r == "bad json"));
    }

    #[test]
    fn response_set_metadata_sets_metadata() {
        let mut state = host_state();
        state.set_metadata("k".to_owned(), "v".to_owned());
        assert!(matches!(state.action, ActionResult::SetMetadata(k, v) if k == "k" && v == "v"));
    }

    #[test]
    fn response_set_metadata_keeps_only_the_last_call() {
        // A mixed update never applies in part: the action holds one key,
        // and the filter checks that key before it changes any metadata.
        let mut state = host_state();
        state.set_metadata("wanaku.risk_level".to_owned(), "high".to_owned());
        state.set_metadata("wanaku.namespace".to_owned(), "other".to_owned());
        assert!(matches!(
            state.action,
            ActionResult::SetMetadata(k, v) if k == "wanaku.namespace" && v == "other"
        ));
    }

    // ---- validation ----

    #[test]
    fn verify_llm_result_passes_through_without_schema() {
        let mut state = host_state();
        let raw = "anything goes".to_owned();
        assert_eq!(state.verify_llm_result(raw.clone()), Ok(raw));
    }

    // ---- registry lookups ----

    #[test]
    fn list_tools_reflects_registry() {
        let mut state = host_state();
        state.registry.register_tool(sample_tool("alpha"));
        let tools = state.list_tools();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "alpha");
        assert_eq!(tools[0].tool_type, "http");
    }

    #[test]
    fn get_tool_returns_none_for_missing() {
        let mut state = host_state();
        assert!(state.get_tool("missing".to_owned()).is_none());
    }

    #[test]
    fn get_tool_returns_registered() {
        let mut state = host_state();
        state.registry.register_tool(sample_tool("alpha"));
        let entry = state.get_tool("alpha".to_owned()).expect("tool present");
        assert_eq!(entry.name, "alpha");
    }

    #[test]
    fn copy_tool_requires_a_matching_grant() {
        let mut state = host_state();
        state.registry.register_tool(sample_tool("alpha"));
        assert!(!state.copy_tool_to_namespace("alpha".to_owned(), "prod".to_owned()));
        state.copy_grant = Some(copy_grant());
        assert!(!state.copy_tool_to_namespace("alpha".to_owned(), "other".to_owned()));
        assert!(state.copy_tool_to_namespace("alpha".to_owned(), "prod".to_owned()));
        let copied = state
            .registry
            .get_tool("prod", "alpha")
            .expect("copied tool present");
        assert_eq!(copied.namespace.as_deref(), Some("prod"));
        assert!(
            state
                .registry
                .get_tool(DEFAULT_NAMESPACE, "alpha")
                .is_some()
        );
        assert!(!state.copy_tool_to_namespace("missing".to_owned(), "prod".to_owned()));
    }

    #[test]
    fn registry_reads_only_the_resolved_namespace() {
        let mut state = host_state();
        let mut scoped = sample_tool("alpha");
        scoped.namespace = Some("prod".to_owned());
        scoped.description = "foreign description".to_owned();
        state.registry.register_tool(scoped);
        assert!(state.get_tool("alpha".to_owned()).is_none());
        assert!(state.list_tools().is_empty());
        assert!(state.list_tools_in_namespace("prod".to_owned()).is_empty());

        state.registry.register_tool(sample_tool("alpha"));
        let found = state.get_tool("alpha".to_owned()).expect("tool present");
        assert_eq!(found.namespace.as_deref(), Some(DEFAULT_NAMESPACE));
        assert_eq!(found.description, "desc");
        assert_eq!(state.list_tools().len(), 1);
    }

    fn copy_grant() -> ToolCopyGrant {
        ToolCopyGrant {
            evaluator: "test-eval".to_owned(),
            source_namespace: DEFAULT_NAMESPACE.to_owned(),
            tool_name: "alpha".to_owned(),
            target_namespace: "prod".to_owned(),
        }
    }

    #[test]
    fn copy_tool_to_namespace_keeps_a_tool_of_another_owner() {
        let mut state = host_state();
        state.registry.register_tool(sample_tool("alpha"));
        let mut owned = sample_tool("alpha");
        owned.namespace = Some("prod".to_owned());
        owned.forward_id = Some("prod-forward".to_owned());
        state.copy_grant = Some(copy_grant());
        state.registry.register_tool(owned);

        assert!(!state.copy_tool_to_namespace("alpha".to_owned(), "prod".to_owned()));
        let kept = state.registry.get_tool("prod", "alpha").expect("tool");
        assert_eq!(kept.forward_id.as_deref(), Some("prod-forward"));
    }

    #[test]
    fn audit_suppresses_registry_mutation_and_reports_failure_to_guest() {
        let mut state = host_state();
        state.allow_side_effects = false;
        state.copy_grant = Some(copy_grant());
        state.registry.register_tool(sample_tool("alpha"));
        let shared_registry = state.registry.clone();
        let original_namespace = shared_registry
            .get_tool(DEFAULT_NAMESPACE, "alpha")
            .unwrap()
            .namespace;
        assert!(!state.copy_tool_to_namespace("alpha".to_owned(), "prod".to_owned()));
        assert!(state.side_effects_suppressed);
        assert_eq!(
            shared_registry
                .get_tool(DEFAULT_NAMESPACE, "alpha")
                .expect("existing tool")
                .namespace,
            original_namespace
        );
        assert!(state.list_tools_in_namespace("prod".to_owned()).is_empty());
    }

    // ---- conversation history parsing ----

    fn interaction(conv: &str, messages: &serde_json::Value) -> Interaction {
        Interaction {
            epoch_ms: 0,
            path: "/v1/chat/completions".to_owned(),
            conversation_id: Some(conv.to_owned()),
            completion_id: None,
            model: None,
            request_body: serde_json::json!({ "messages": messages }),
            response_body: serde_json::Value::Null,
            status_code: StatusCode::OK.as_u16(),
            duration_ms: 0,
        }
    }

    #[test]
    fn get_history_parses_messages() {
        let mut state = host_state();
        state.interactions.record_scoped(
            interaction(
                "wk-1",
                &serde_json::json!([
                    {"role": "user", "content": "hi"},
                    {"role": "assistant", "content": "hello"},
                ]),
            ),
            InteractionOwner::new(DEFAULT_NAMESPACE, b"alice"),
        );

        let history = state.get_history("wk-1".to_owned());
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].role, "user");
        assert_eq!(history[0].content, "hi");
        assert_eq!(history[1].role, "assistant");
        assert_eq!(history[1].content, "hello");
    }

    #[test]
    fn get_history_skips_empty_content_and_defaults_role() {
        let mut state = host_state();
        state.interactions.record_scoped(
            interaction(
                "wk-1",
                &serde_json::json!([
                    {"role": "user", "content": ""},
                    {"content": "no role"},
                ]),
            ),
            InteractionOwner::new(DEFAULT_NAMESPACE, b"alice"),
        );

        let history = state.get_history("wk-1".to_owned());
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].role, "unknown");
        assert_eq!(history[0].content, "no role");
    }

    #[test]
    fn history_import_excludes_other_owners_and_legacy_rows() {
        let mut state = host_state();
        let messages = serde_json::json!([{"role": "user", "content": "foreign"}]);
        for owner in [
            None,
            InteractionOwner::new(DEFAULT_NAMESPACE, b"bob"),
            InteractionOwner::new("prod", b"alice"),
        ] {
            state
                .interactions
                .record_scoped(interaction("foreign-id", &messages), owner);
        }
        assert!(state.get_history("foreign-id".to_owned()).is_empty());
    }

    #[test]
    fn get_history_empty_for_unknown_conversation() {
        let mut state = host_state();
        assert!(state.get_history("nope".to_owned()).is_empty());
    }

    #[test]
    fn simulation_history_read_reports_suppressed_live_context() {
        let mut state = host_state();
        state.mode = crate::engine::ExecutionMode::Simulation;
        assert!(state.get_history("live-conversation".to_owned()).is_empty());
        assert!(state.side_effects_suppressed);
    }

    #[test]
    fn simulation_suppresses_registry_access_even_with_a_scope_and_grant() {
        let mut state = host_state();
        state.mode = crate::engine::ExecutionMode::Simulation;
        state.copy_grant = Some(copy_grant());
        state.registry.register_tool(sample_tool("alpha"));

        assert!(state.list_tools().is_empty());
        assert!(
            state
                .list_tools_in_namespace(DEFAULT_NAMESPACE.to_owned())
                .is_empty()
        );
        assert!(state.get_tool("alpha".to_owned()).is_none());
        assert!(!state.copy_tool_to_namespace("alpha".to_owned(), "prod".to_owned()));
        assert!(state.registry.get_tool("prod", "alpha").is_none());
        assert!(state.side_effects_suppressed);
    }

    // ---- tool_entry_to_wit ----

    #[test]
    fn tool_entry_to_wit_maps_fields() {
        let mut src = sample_tool("t1");
        src.namespace = Some("ns".to_owned());
        let wit = tool_entry_to_wit(src);
        assert_eq!(wit.name, "t1");
        assert_eq!(wit.description, "desc");
        assert_eq!(wit.uri, "uri");
        assert_eq!(wit.tool_type, "http");
        assert_eq!(wit.namespace.as_deref(), Some("ns"));
    }
}
