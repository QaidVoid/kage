//! Tools that a tool calls during a run.

use std::sync::atomic::{AtomicUsize, Ordering};

use kage_core::{ToolCallId, ToolOutput};
use kage_loop::Hooks;
use kage_tools::{ToolCaller, ToolContext, ToolError, ToolRegistry};

use crate::permissions::PermissionGate;

/// Runs the tools of one run for each other, each call through the
/// permission gate of the run. What a tool gets back is within the limits of
/// what the model gets from the same call.
pub(super) struct GatedCalls {
    tools: ToolRegistry,
    gate: PermissionGate,
    made: AtomicUsize,
}

impl GatedCalls {
    /// Calls of `tools` judged by `gate`.
    pub(super) fn new(tools: ToolRegistry, gate: PermissionGate) -> Self {
        Self {
            tools,
            gate,
            made: AtomicUsize::new(0),
        }
    }
}

impl std::fmt::Debug for GatedCalls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GatedCalls").finish_non_exhaustive()
    }
}

impl ToolCaller for GatedCalls {
    fn call(
        &self,
        name: &str,
        mut input: serde_json::Value,
        cx: &ToolContext<'_>,
    ) -> Result<ToolOutput, ToolError> {
        let refused = |why: &str| Err(ToolError::Other(format!("`{name}`: {why}")));
        let Some(tool) = self.tools.get(name) else {
            return refused("there is no such tool");
        };
        if tool.runs_alone() {
            return refused("another tool cannot call this one");
        }
        let made = self.made.fetch_add(1, Ordering::Relaxed);
        let parent = cx.call_id().map_or("call", |id| id.0.as_str());
        let id = ToolCallId::new(format!("{parent}:{made}"));
        if let Some(refusal) = self.gate.clone().before_tool_call(&id, name, &mut input) {
            return Ok(refusal);
        }
        let mut output = tool.execute(input, &cx.clone().with_call_id(&id))?;
        output.text = cx
            .output_limits()
            .apply(output.text, tool.keeps(), cx.output_dir(), &id.0);
        Ok(output)
    }
}
