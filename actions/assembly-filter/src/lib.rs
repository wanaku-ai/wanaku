#[allow(warnings)]
mod bindings;

use bindings::Guest;
use bindings::wanaku::evaluator::types::EvaluationContext;

struct AssemblyFilter;

impl Guest for AssemblyFilter {
    fn evaluate(ctx: EvaluationContext) {
        let approved: Vec<String> = match serde_json::from_str(&ctx.llm_result) {
            Ok(names) => names,
            Err(_) => {
                bindings::wanaku::evaluator::log::warn(
                    "Failed to parse LLM result as tool name array, returning all tools",
                );
                bindings::wanaku::evaluator::response::pass();
                return;
            }
        };

        if approved.is_empty() {
            bindings::wanaku::evaluator::log::info(
                "LLM returned empty tool list, returning all tools (fail-open)",
            );
            bindings::wanaku::evaluator::response::pass();
            return;
        }

        let assembled: Vec<_> = approved
            .into_iter()
            .filter(|name| bindings::wanaku::evaluator::registry::get_tool(name).is_some())
            .collect();
        bindings::wanaku::evaluator::log::info(&format!(
            "Selected {} tools in namespace '{}'",
            assembled.len(),
            ctx.namespace,
        ));

        bindings::wanaku::evaluator::response::filter_tools(&assembled);
    }
}

bindings::export!(AssemblyFilter with_types_in bindings);
