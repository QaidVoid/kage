//! Rehearsal serving of the dormant hook registry. Nothing at startup
//! reads it, so it compiles for tests only until a later task cuts
//! over: the hook view reads one merged [`HookRegistry`], and the
//! request-change indicator folds one transform turn's provenance.

use kage_plugin::hooks::HookRegistry;
use serde::Serialize;

/// One row of the hook view: one merged handler entry.
#[derive(Serialize)]
pub(crate) struct HookRow {
    /// Qualified handler id, `owner.name`.
    pub id: String,
    /// The hook point the handler subscribes to.
    pub event: String,
    /// The dispatch mode the point's kind maps to.
    pub mode: String,
    /// The named group the handler joined, if any.
    pub group: String,
    /// The match pattern over the point's match value.
    pub pattern: String,
    /// Whether the handler is removed before its first call.
    pub once: bool,
    /// Run order within one point: a larger priority first.
    pub priority: i64,
    /// Registry layer.
    pub layer: u64,
    /// Owning package.
    pub owner: String,
    /// Load position across the merged registry.
    pub order: u64,
}

/// Every merged hook entry of `registry`, in load order.
#[must_use]
pub(crate) fn hook_rows(registry: &HookRegistry) -> Vec<HookRow> {
    registry
        .in_load_order()
        .into_iter()
        .map(|entry| HookRow {
            id: entry.id.clone(),
            event: entry.event.clone(),
            mode: entry.mode.as_str().to_owned(),
            group: entry.group.clone().unwrap_or_default(),
            pattern: entry.pattern.clone(),
            once: entry.once,
            priority: entry.priority,
            layer: entry.provenance.layer,
            owner: entry.provenance.owner.clone(),
            order: entry.order,
        })
        .collect()
}

#[cfg(test)]
mod tests;
