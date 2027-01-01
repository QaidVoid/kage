//! What a recorded session spent and did, rebuilt from its file for
//! `_kage/session/usage`.

use std::collections::{BTreeMap, HashMap};

use kage_acp::acp::{FileEdit, ModelUsage, SessionUsageResponse, ToolCalls};
use kage_core::Content;
use kage_core::protocol::TimelineItem;
use kage_jsonrpc::RpcError;
use kage_provider::ProviderRegistry;
use kage_session::ReplayResult;
use kage_tools::LineChange;

use super::CliAcpAgent;

impl CliAcpAgent {
    /// What the recorded session `client_id` names spent and did.
    pub(super) fn usage(&self, client_id: &str) -> Result<SessionUsageResponse, RpcError> {
        let path = self.recorded_path(client_id)?;
        let replay = kage_session::replay(&path).map_err(|e| RpcError::internal(e.to_string()))?;
        Ok(report(&replay, &self.host.providers().registry))
    }
}

/// The usage report of `replay`, legacy usage priced with `registry`.
fn report(replay: &ReplayResult, registry: &ProviderRegistry) -> SessionUsageResponse {
    let mut prompts = 0u32;
    let mut compactions = 0u32;
    let mut tools: BTreeMap<&str, u32> = BTreeMap::new();
    let mut calls = HashMap::new();
    let mut edits: BTreeMap<String, LineChange> = BTreeMap::new();
    for item in &replay.timeline {
        let message = match item {
            TimelineItem::Message(message) => message,
            TimelineItem::Compaction(_) => {
                compactions += 1;
                continue;
            }
            TimelineItem::TurnField { .. } | TimelineItem::RunStopped(_) => continue,
        };
        if super::sessions::opens_run(message) {
            prompts += 1;
        }
        for block in &message.content {
            match block {
                Content::ToolCall { id, name, input } => {
                    *tools.entry(name).or_default() += 1;
                    calls.insert(id, (name, input));
                }
                Content::ToolResultBlock {
                    call_id,
                    is_error: false,
                    ..
                } => {
                    if let Some((path, lines)) = calls
                        .get(call_id)
                        .and_then(|(name, input)| kage_tools::file_change(name, input))
                    {
                        edits.entry(path).or_default().add(lines);
                    }
                }
                _ => {}
            }
        }
    }
    let mut tools: Vec<ToolCalls> = tools
        .into_iter()
        .map(|(tool, calls)| ToolCalls {
            tool: tool.to_owned(),
            calls,
        })
        .collect();
    tools.sort_by_key(|tool| std::cmp::Reverse(tool.calls));
    let mut edits: Vec<FileEdit> = edits
        .into_iter()
        .map(|(path, lines)| FileEdit {
            path,
            added: lines.added,
            removed: lines.removed,
        })
        .collect();
    edits.sort_by_key(|edit| std::cmp::Reverse(edit.added.saturating_add(edit.removed)));
    SessionUsageResponse {
        models: crate::engine::models_from_replay(replay, registry)
            .into_iter()
            .map(|(model, row)| ModelUsage {
                model,
                input: row.usage.input,
                output: row.usage.output,
                cache_read: row.usage.cache_read,
                cache_write: row.usage.cache_write,
                cost: row.cost,
                cost_status: super::bridge::wire_cost_status(row.cost_status),
            })
            .collect(),
        prompts,
        tools,
        compactions,
        model_ms: replay.times.model_ms,
        busy_ms: replay.times.busy_ms,
        started_at: Some(replay.header.ts.to_rfc3339()),
        edits,
    }
}
